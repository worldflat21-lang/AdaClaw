use adaclaw_core::provider::{Provider, ProviderCapabilities};

/// Runtime construction options forwarded from `ProviderConfig`.
#[derive(Debug, Clone, Default)]
pub struct ProviderOptions {
    pub max_tokens: Option<u32>,
    pub timeout_secs: Option<u64>,
}

/// Boxed factory function creating a provider instance with API key, base URL,
/// and optional per-provider runtime parameters (`max_tokens`, `timeout_secs`).
pub type ProviderFactory =
    Box<dyn Fn(Option<&str>, Option<&str>, &ProviderOptions) -> Box<dyn Provider> + Send + Sync>;

pub struct ProviderSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub local: bool,
    pub capabilities: ProviderCapabilities,
    pub factory: ProviderFactory,
}

pub fn build_registry() -> Vec<ProviderSpec> {
    vec![
        // ── Standalone native providers ──────────────────────────────────────
        crate::openai::spec(),
        crate::anthropic::spec(),
        crate::gemini::spec(),
        crate::ollama::spec(),
        // ── OpenAI-compatible providers (table-driven) ───────────────────────
        crate::openai_compat::spec_for("deepseek"),
        crate::openai_compat::spec_for("groq"),
        crate::openai_compat::spec_for("openrouter"),
        crate::openai_compat::spec_for("gemini-compat"),
        crate::openai_compat::spec_for("mistral"),
        crate::openai_compat::spec_for("xai"),
        crate::openai_compat::spec_for("qwen"),
        crate::openai_compat::spec_for("glm"),
        crate::openai_compat::spec_for("moonshot"),
        crate::openai_compat::spec_for("minimax"),
    ]
}
