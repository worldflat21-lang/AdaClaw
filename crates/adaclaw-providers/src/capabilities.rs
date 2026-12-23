//! Model-level capability detection and OpenAI reasoning-model classification.
//!
//! Capabilities such as vision, extended reasoning, prompt caching, and context
//! window vary **per model**, not just per provider. Centralizing resolution here
//! prevents sending images to text-only models (HTTP 400) or withholding vision
//! from multimodal models hosted on mixed providers (Groq, Mistral, Ollama, etc.).

use adaclaw_core::provider::ProviderCapabilities;

/// Returns `true` for OpenAI reasoning model families (`o1`, `o3`, `o4-*`, `gpt-5*`)
/// that use `max_completion_tokens`, `role: "developer"`, and disallow arbitrary
/// `temperature` values.
pub fn is_openai_reasoning_model(model: &str) -> bool {
    let m = strip_vendor_prefix(model).to_ascii_lowercase();
    m == "o1"
        || m.starts_with("o1-")
        || m == "o3"
        || m.starts_with("o3-")
        || m.starts_with("o4-")
        || m == "gpt-5"
        || (m.starts_with("gpt-5") && !m.contains("chat"))
}

/// Resolve accurate model-level capabilities from `(provider, model, default_caps)`.
pub fn resolve_model_capabilities(
    provider: &str,
    model: &str,
    default_caps: &ProviderCapabilities,
) -> ProviderCapabilities {
    let raw = model.to_ascii_lowercase();
    let m = strip_vendor_prefix(&raw);
    let mut caps = default_caps.clone();

    // ── Vision detection ─────────────────────────────────────────────────────
    if is_known_text_only_model(m) {
        caps.vision = false;
    } else if is_known_vision_model(m) {
        caps.vision = true;
    }

    // ── Reasoning / Thinking detection ───────────────────────────────────────
    caps.reasoning = is_openai_reasoning_model(m)
        || m.contains("reasoner")
        || m.contains("deepseek-r1")
        || m.starts_with("qwq")
        || m.contains("thinking")
        || m.starts_with("claude-3-7")
        || m.starts_with("claude-sonnet-4")
        || m.starts_with("claude-opus-4")
        || m.starts_with("claude-haiku-4")
        || m.starts_with("claude-4")
        || m.starts_with("gemini-2.5")
        || m.starts_with("gemini-3")
        || m.starts_with("kimi-k2");

    // ── Prompt caching support ───────────────────────────────────────────────
    caps.prompt_caching = provider == "anthropic"
        || provider == "openai"
        || provider == "gemini"
        || provider == "deepseek";

    // ── Context window heuristics ────────────────────────────────────────────
    caps.context_window = infer_context_window(m, default_caps.context_window);

    caps
}

fn strip_vendor_prefix(model: &str) -> &str {
    // Handles OpenRouter-style `anthropic/claude-sonnet-4` or `openai/gpt-4o`.
    model.rsplit('/').next().unwrap_or(model)
}

fn is_known_text_only_model(m: &str) -> bool {
    m.starts_with("deepseek-chat")
        || m.starts_with("deepseek-reasoner")
        || m.starts_with("deepseek-v3")
        || m.starts_with("deepseek-r1")
        || m.starts_with("qwen-turbo")
        || m.starts_with("qwen-long")
        || m.starts_with("qwen2.5-coder")
        || m.starts_with("qwen3-coder")
        || m == "grok-3"
        || m == "grok-3-mini"
        || m == "glm-4"
        || m == "glm-4-flash"
        || m == "glm-4-air"
        || m == "glm-4-plus"
        || m.starts_with("codestral")
        || m.starts_with("gpt-3.5")
}

fn is_known_vision_model(m: &str) -> bool {
    m.contains("vision")
        || m.contains("-vl")
        || m.contains("4v")
        || m.contains("4.5v")
        || m.contains("4.6v")
        || m.starts_with("gpt-4o")
        || m.starts_with("gpt-4.1")
        || m.starts_with("gpt-5")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("claude-3")
        || m.starts_with("claude-sonnet-4")
        || m.starts_with("claude-opus-4")
        || m.starts_with("claude-haiku-4")
        || m.starts_with("claude-4")
        || m.starts_with("gemini-")
        || m.starts_with("pixtral")
        || m.starts_with("llama-4")
        || m.starts_with("llava")
        || m.starts_with("gemma3")
        || m.starts_with("qvq")
        || m.starts_with("kimi-k2.5")
        || m.starts_with("grok-4")
}

fn infer_context_window(m: &str, fallback: u32) -> u32 {
    if m.starts_with("gemini-2")
        || m.starts_with("gemini-3")
        || m.starts_with("gemini-1.5")
        || m.starts_with("gpt-4.1")
    {
        1_000_000
    } else if m.starts_with("gpt-5") {
        400_000
    } else if m.starts_with("claude-")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("o1")
    {
        200_000
    } else if m.starts_with("gpt-4o")
        || m.starts_with("deepseek-")
        || m.starts_with("qwen")
        || m.starts_with("glm-")
        || m.starts_with("kimi-")
        || m.starts_with("grok-")
        || m.starts_with("mistral-")
    {
        128_000
    } else if fallback > 0 {
        fallback
    } else {
        128_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_openai_reasoning_models() {
        assert!(is_openai_reasoning_model("o3"));
        assert!(is_openai_reasoning_model("o3-mini"));
        assert!(is_openai_reasoning_model("o4-mini"));
        assert!(is_openai_reasoning_model("gpt-5"));
        assert!(is_openai_reasoning_model("openai/o3-mini"));
        assert!(!is_openai_reasoning_model("gpt-4o"));
        assert!(!is_openai_reasoning_model("gpt-4.1"));
    }

    #[test]
    fn resolves_mixed_provider_vision_accurately() {
        let base = ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            ..Default::default()
        };
        assert!(!resolve_model_capabilities("qwen", "qwen-turbo", &base).vision);
        assert!(resolve_model_capabilities("qwen", "qwen2.5-vl-72b", &base).vision);
        assert!(resolve_model_capabilities("mistral", "pixtral-large", &base).vision);
        assert!(resolve_model_capabilities("groq", "llama-4-scout", &base).vision);
        assert!(resolve_model_capabilities("ollama", "llava:latest", &base).vision);
        assert_eq!(
            resolve_model_capabilities("gemini", "gemini-2.5-pro", &base).context_window,
            1_000_000
        );
    }
}
