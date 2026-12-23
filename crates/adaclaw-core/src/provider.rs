use crate::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Capabilities supported by a provider or a specific model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub native_tool_calling: bool,
    pub vision: bool,
    pub streaming: bool,
    /// Model supports reasoning / extended thinking tokens.
    #[serde(default)]
    pub reasoning: bool,
    /// Provider supports explicit prompt-caching breakpoints (e.g. Anthropic `cache_control`).
    #[serde(default)]
    pub prompt_caching: bool,
    /// Context window size in tokens (`0` means unspecified — engine falls back to default).
    #[serde(default)]
    pub context_window: u32,
}

/// A single tool invocation requested by the model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    /// Provider-assigned id linking a call to its result.
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Extended-thinking / chain-of-thought block returned by reasoning models
/// (Anthropic Extended Thinking, Gemini `thoughtSignature`, DeepSeek-R1, etc.).
///
/// Preserved on `ChatMessage` so multi-turn tool loops can faithfully echo
/// cryptographic thinking signatures back to providers that require them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThinkingBlock {
    /// Plaintext thinking text (or opaque `data` when `redacted == true`).
    pub text: String,
    /// Optional cryptographic signature (`thinking.signature` / `thoughtSignature`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// True for Anthropic `redacted_thinking` blocks where `text` holds opaque data.
    #[serde(default)]
    pub redacted: bool,
}

/// Token usage reported by the provider for a single completion.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    /// Input tokens served from prompt cache (OpenAI `cached_tokens` / Anthropic `cache_read_input_tokens`).
    #[serde(default)]
    pub cached_input_tokens: u32,
    /// Input tokens written into prompt cache (Anthropic `cache_creation_input_tokens`).
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    /// Reasoning / thinking tokens billed inside completion output.
    #[serde(default)]
    pub reasoning_tokens: u32,
}

/// An image attached to a message, for vision-capable models.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ImageData {
    /// MIME type, e.g. `"image/png"` or `"image/jpeg"`.
    pub media_type: String,
    /// Base64-encoded image bytes (no `data:` prefix).
    pub data_base64: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Tool calls issued by this (assistant) message. Empty for ordinary turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// When `Some`, this message is a tool *result* answering the [`ToolCall`] with this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Images attached to this message, for vision-capable providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageData>,
    /// Extended-thinking blocks produced alongside an assistant message (required for
    /// Anthropic/Gemini signature round-tripping in tool loops).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_blocks: Vec<ThinkingBlock>,
}

impl ChatMessage {
    /// An ordinary text message (no tool metadata).
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            images: Vec::new(),
            thinking_blocks: Vec::new(),
        }
    }

    /// A user turn carrying one or more images alongside its text.
    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageData>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            images,
            thinking_blocks: Vec::new(),
        }
    }

    /// An assistant turn that issued one or more tool calls.
    pub fn assistant_tool_calls(content: impl Into<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
            images: Vec::new(),
            thinking_blocks: Vec::new(),
        }
    }

    /// An assistant turn with both tool calls and extended-thinking blocks.
    pub fn assistant_tool_calls_with_thinking(
        content: impl Into<String>,
        calls: Vec<ToolCall>,
        thinking_blocks: Vec<ThinkingBlock>,
    ) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
            images: Vec::new(),
            thinking_blocks,
        }
    }

    /// A tool-result turn answering a previous [`ToolCall`].
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            images: Vec::new(),
            thinking_blocks: Vec::new(),
        }
    }
}

/// One segment of a structured system prompt.
///
/// Separating static instructions (with `cache_control = true`) from dynamic
/// per-turn context (recalled memories, runtime state, `cache_control = false`)
/// preserves provider KV / prompt caches across turns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemBlock {
    pub text: String,
    #[serde(default)]
    pub cache_control: bool,
}

impl SystemBlock {
    pub fn cached(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: true,
        }
    }

    pub fn dynamic(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: false,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Optional structured output constraint for providers that support it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        #[serde(default = "default_true")]
        strict: bool,
    },
}

/// Per-request tuning options forwarded to providers that support them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Reasoning effort for OpenAI o-series / GPT-5 / Gemini (`"low"`, `"medium"`, `"high"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Extended thinking token budget (Anthropic / Gemini).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    /// Enable prompt caching breakpoints on system prompt / tools / recent turn.
    #[serde(default)]
    pub enable_prompt_cache: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest<'a> {
    pub messages: &'a [ChatMessage],
    pub system: Option<&'a str>,
    /// Structured system prompt blocks (takes precedence over `system` when non-empty).
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub system_blocks: &'a [SystemBlock],
    #[serde(default)]
    pub options: RequestOptions,
}

impl<'a> ChatRequest<'a> {
    /// Simple constructor using a single optional system prompt string.
    pub fn new(messages: &'a [ChatMessage], system: Option<&'a str>) -> Self {
        Self {
            messages,
            system,
            system_blocks: &[],
            options: RequestOptions::default(),
        }
    }

    /// Constructor using structured cache-aware system prompt blocks.
    pub fn with_blocks(
        messages: &'a [ChatMessage],
        system_blocks: &'a [SystemBlock],
        options: RequestOptions,
    ) -> Self {
        Self {
            messages,
            system: None,
            system_blocks,
            options,
        }
    }

    /// Flatten `system_blocks` or `system` into a single joined string for
    /// providers that only accept a flat system prompt.
    pub fn combined_system(&self) -> Option<String> {
        if !self.system_blocks.is_empty() {
            let joined = self
                .system_blocks
                .iter()
                .map(|b| b.text.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        } else {
            self.system
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatResponse {
    pub content: String,
    /// Chain-of-thought reasoning text returned by thinking/reasoning models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Structured thinking blocks (preserving Anthropic/Gemini signatures).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_blocks: Vec<ThinkingBlock>,
    /// Native tool calls requested by the model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Token usage reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// One item in a streaming chat response.
#[derive(Debug, Clone)]
pub enum StreamChunk {
    /// Incremental text appended to the assistant message.
    Delta(String),
    /// Incremental reasoning / thinking delta (DeepSeek-R1, Claude Extended Thinking, etc.).
    ReasoningDelta(String),
    /// Terminal chunk with the complete response.
    Done(ChatResponse),
}

/// A boxed, owned stream of [`StreamChunk`]s.
pub type ChatStream = BoxStream<'static, Result<StreamChunk>>;

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> ProviderCapabilities;

    /// Model-specific capability resolution. Providers that host heterogeneous
    /// model families override this so text-only vs vision vs reasoning models
    /// are handled accurately.
    fn model_capabilities(&self, _model: &str) -> ProviderCapabilities {
        self.capabilities()
    }

    fn supports_native_tools(&self) -> bool {
        self.capabilities().native_tool_calling
    }
    fn supports_native_tools_for(&self, model: &str) -> bool {
        self.model_capabilities(model).native_tool_calling
    }
    fn supports_vision(&self) -> bool {
        self.capabilities().vision
    }
    fn supports_vision_for(&self, model: &str) -> bool {
        self.model_capabilities(model).vision
    }
    fn context_window_for(&self, model: &str) -> u32 {
        let cw = self.model_capabilities(model).context_window;
        if cw > 0 { cw } else { 128_000 }
    }

    async fn chat(&self, req: ChatRequest<'_>, model: &str, temp: f64) -> Result<ChatResponse>;

    async fn chat_with_tools(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        let _ = tools;
        self.chat(req, model, temp).await
    }

    async fn chat_stream(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatStream> {
        let resp = self.chat_with_tools(req, tools, model, temp).await?;
        let mut chunks: Vec<Result<StreamChunk>> = Vec::new();
        if let Some(ref reasoning) = resp.reasoning_content
            && !reasoning.is_empty()
        {
            chunks.push(Ok(StreamChunk::ReasoningDelta(reasoning.clone())));
        }
        if !resp.content.is_empty() {
            chunks.push(Ok(StreamChunk::Delta(resp.content.clone())));
        }
        chunks.push(Ok(StreamChunk::Done(resp)));
        Ok(Box::pin(futures_util::stream::iter(chunks)))
    }

    async fn chat_with_system(
        &self,
        system: Option<&str>,
        msg: &str,
        model: &str,
        temp: f64,
    ) -> Result<String>;

    async fn warmup(&self) -> Result<()> {
        Ok(())
    }

    async fn list_models(&self) -> Result<Option<Vec<String>>> {
        Ok(None)
    }
}
