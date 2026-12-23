use crate::registry::{ProviderOptions, build_registry};
use adaclaw_core::provider::Provider;
use anyhow::{Result, anyhow};

/// Create a provider instance by name or alias with default options.
pub fn create_provider(
    name_or_alias: &str,
    key: Option<&str>,
    url: Option<&str>,
) -> Result<Box<dyn Provider>> {
    create_provider_with_options(name_or_alias, key, url, &ProviderOptions::default())
}

/// Create a provider instance by name or alias, forwarding `max_tokens` and `timeout_secs`.
pub fn create_provider_with_options(
    name_or_alias: &str,
    key: Option<&str>,
    url: Option<&str>,
    opts: &ProviderOptions,
) -> Result<Box<dyn Provider>> {
    for spec in build_registry() {
        if spec.name == name_or_alias || spec.aliases.contains(&name_or_alias) {
            return Ok((spec.factory)(key, url, opts));
        }
    }
    Err(anyhow!(
        "Provider not found for: '{}'. Run `adaclaw models` or check config.toml.",
        name_or_alias
    ))
}

/// Return the names of all registered providers.
pub fn list_providers() -> Vec<&'static str> {
    build_registry().into_iter().map(|s| s.name).collect()
}
