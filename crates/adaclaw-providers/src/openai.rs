use crate::capabilities::{is_openai_reasoning_model, resolve_model_capabilities};
use crate::client::{build_http_client, parse_retry_after};
use crate::error::ProviderError;
use crate::registry::{ProviderOptions, ProviderSpec};
use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use secrecy::{ExposeSecret, Secret};
use serde_json::Value;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

pub struct OpenAiProvider {
    key: Option<Secret<String>>,
    base_url: String,
    client: Client,
    default_max_tokens: Option<u32>,
}

impl OpenAiProvider {
    pub fn new(key: Option<&str>, url: Option<&str>) -> Self {
        Self::with_options(key, url, &ProviderOptions::default())
    }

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

    fn build_request_body(
        &self,
        req: &ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
        stream: bool,
    ) -> Value {
        let reasoning = is_openai_reasoning_model(model);
        let messages = crate::openai_proto::build_messages_with_role(req, reasoning);

        let mut body = serde_json::json!({
            "model": model,
            "messages": messages,
        });

        let max_tokens = req.options.max_tokens.or(self.default_max_tokens);
        if reasoning {
            // OpenAI o1/o3/o4/gpt-5 reject arbitrary `temperature` and expect `max_completion_tokens`.
            if let Some(mt) = max_tokens {
                body["max_completion_tokens"] = Value::from(mt);
            }
            if let Some(ref effort) = req.options.reasoning_effort {
                body["reasoning_effort"] = Value::String(effort.clone());
            }
        } else {
            body["temperature"] = Value::from(temp);
            if let Some(mt) = max_tokens {
                body["max_tokens"] = Value::from(mt);
            }
        }

        if let Some(ref fmt) = req.options.response_format {
            body["response_format"] = crate::openai_proto::build_response_format(fmt);
        }

        if !tools.is_empty() {
            body["tools"] = Value::Array(crate::openai_proto::build_tools(tools));
        }

        if stream {
            body["stream"] = Value::Bool(true);
            body["stream_options"] = serde_json::json!({"include_usage": true});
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
        let content = message["content"].as_str().unwrap_or("").to_string();
        let reasoning_content = message["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        Ok(ChatResponse {
            content,
            reasoning_content,
            thinking_blocks: Vec::new(),
            tool_calls: crate::openai_proto::parse_tool_calls(message),
            usage: crate::openai_proto::parse_usage(&data),
        })
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: false,
            prompt_caching: true,
            context_window: 128_000,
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

pub fn spec() -> ProviderSpec {
    ProviderSpec {
        name: "openai",
        aliases: &[
            "gpt-4o",
            "gpt-4.1",
            "gpt-5",
            "o1",
            "o3",
            "o4-mini",
            "gpt-4",
            "gpt-4-turbo",
            "gpt-3.5-turbo",
        ],
        local: false,
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: false,
            prompt_caching: true,
            context_window: 128_000,
        },
        factory: Box::new(|key, url, opts| Box::new(OpenAiProvider::with_options(key, url, opts))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::provider::RequestOptions;

    #[test]
    fn reasoning_model_uses_developer_role_and_omits_temperature() {
        let p = OpenAiProvider::new(Some("sk-test"), None);
        let history = vec![ChatMessage::new("user", "solve")];
        let mut req = ChatRequest::new(&history, Some("system instructions"));
        req.options = RequestOptions {
            max_tokens: Some(4096),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let body = p.build_request_body(&req, &[], "o3-mini", 0.7, false);
        assert!(body.get("temperature").is_none());
        assert_eq!(body["max_completion_tokens"], 4096);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["messages"][0]["role"], "developer");
    }

    #[test]
    fn standard_model_uses_system_role_and_temperature() {
        let p = OpenAiProvider::new(Some("sk-test"), None);
        let history = vec![ChatMessage::new("user", "hi")];
        let req = ChatRequest::new(&history, Some("be helpful"));
        let body = p.build_request_body(&req, &[], "gpt-4o", 0.5, false);
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["messages"][0]["role"], "system");
    }
}
