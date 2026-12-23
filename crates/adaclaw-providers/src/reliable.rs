//! `ReliabilityChain` — Production-grade high-availability Provider wrapper.
//!
//! Features:
//! 1. **Error classification** — separates retryable (5xx/Timeout) from non-retryable (400/401/402/403/404/422)
//! 2. **Jittered exponential backoff** — avoids thundering herds on transient upstream failures
//! 3. **`Retry-After` honoring** — retries short rate limits on single-provider chains instead of blindly tripping a 60s lockout
//! 4. **Single-mutex `CooldownTracker`** — eliminates lock-gap races and Mutex poison panics
//! 5. **Cross-provider failover with per-provider model mapping** — prevents sending `claude-*` to OpenAI
//! 6. **Real `chat_stream` streaming failover** — retries/fails over on pre-first-byte errors and records mid-stream failures

use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities, StreamChunk,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

use crate::error::{ProviderError, ProviderErrorKind, classify_error};

const MAX_RETRIES: u32 = 3;
const INITIAL_BACKOFF_MS: u64 = 1_000;
const BACKOFF_MULTIPLIER: u64 = 2;
const MAX_BACKOFF_MS: u64 = 30_000;
const COOLDOWN_BASE_SECS: u64 = 60;
const COOLDOWN_MAX_SECS: u64 = 3_600;
/// Maximum `Retry-After` duration we will sleep inline on a single-provider chain.
const MAX_INLINE_RETRY_AFTER_SECS: u64 = 15;

// ── CooldownTracker ───────────────────────────────────────────────────────────

#[derive(Default)]
struct CooldownState {
    cooldowns: HashMap<String, (Instant, Duration)>,
    failure_counts: HashMap<String, u32>,
}

/// Thread-safe, poison-tolerant circuit breaker with exponential cooldown:
/// `min(1h, 1min * 5^min(failures - 1, 3))`.
pub struct CooldownTracker {
    state: Mutex<CooldownState>,
}

impl CooldownTracker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CooldownState::default()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CooldownState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn calculate_cooldown(failure_count: u32) -> Duration {
        let n = failure_count.max(1) as f64;
        let exp = (n - 1.0).min(3.0);
        let secs = (COOLDOWN_BASE_SECS as f64 * 5f64.powf(exp)) as u64;
        Duration::from_secs(secs.min(COOLDOWN_MAX_SECS))
    }

    pub fn is_in_cooldown(&self, provider_name: &str) -> bool {
        let mut st = self.lock_state();
        match st.cooldowns.get(provider_name).copied() {
            None => false,
            Some((since, duration)) if since.elapsed() < duration => true,
            Some(_) => {
                st.cooldowns.remove(provider_name);
                st.failure_counts.remove(provider_name);
                debug!(provider = provider_name, "Circuit breaker auto-recovered");
                false
            }
        }
    }

    pub fn cooldown_remaining(&self, provider_name: &str) -> Duration {
        let st = self.lock_state();
        match st.cooldowns.get(provider_name).copied() {
            Some((since, duration)) => duration.saturating_sub(since.elapsed()),
            None => Duration::ZERO,
        }
    }

    pub fn record_failure(&self, provider_name: &str) {
        self.record_failure_with_min_cooldown(provider_name, None);
    }

    pub fn record_failure_with_min_cooldown(&self, provider_name: &str, min_secs: Option<u64>) {
        let mut st = self.lock_state();
        let count = {
            let c = st
                .failure_counts
                .entry(provider_name.to_string())
                .or_insert(0);
            *c += 1;
            *c
        };
        let mut cooldown = Self::calculate_cooldown(count);
        if let Some(secs) = min_secs {
            cooldown = cooldown.max(Duration::from_secs(secs.min(COOLDOWN_MAX_SECS)));
        }
        st.cooldowns
            .insert(provider_name.to_string(), (Instant::now(), cooldown));
        warn!(
            provider = provider_name,
            consecutive_failures = count,
            cooldown_secs = cooldown.as_secs(),
            "Circuit breaker opened/extended"
        );
    }

    pub fn record_success(&self, provider_name: &str) {
        let mut st = self.lock_state();
        st.failure_counts.remove(provider_name);
        st.cooldowns.remove(provider_name);
    }
}

impl Default for CooldownTracker {
    fn default() -> Self {
        Self::new()
    }
}

// ── FallbackEntry ─────────────────────────────────────────────────────────────

/// One provider entry inside a [`ReliabilityChain`], with an optional
/// provider-specific model override (so failing over from Anthropic to OpenAI
/// sends an OpenAI model ID instead of `claude-*`).
#[derive(Clone)]
pub struct FallbackEntry {
    pub provider: Arc<dyn Provider>,
    pub model_override: Option<String>,
}

impl FallbackEntry {
    pub fn new(provider: Arc<dyn Provider>, model_override: Option<String>) -> Self {
        Self {
            provider,
            model_override,
        }
    }

    fn effective_model<'a>(&'a self, requested: &'a str) -> &'a str {
        self.model_override.as_deref().unwrap_or(requested)
    }
}

/// Compute ±20% jitter using wall-clock nanoseconds (no extra RNG dependency).
fn jittered_ms(base_ms: u64) -> u64 {
    if base_ms < 50 {
        return base_ms;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    // Spread in [0.80, 1.20)
    let factor_pct = 80 + (nanos % 40);
    base_ms.saturating_mul(factor_pct) / 100
}

// ── ReliabilityChain ──────────────────────────────────────────────────────────

pub struct ReliabilityChain {
    entries: Vec<FallbackEntry>,
    tracker: Arc<CooldownTracker>,
    max_retries: u32,
    initial_backoff_ms: u64,
}

impl ReliabilityChain {
    pub fn new(providers: Vec<Box<dyn Provider>>) -> Self {
        let entries = providers
            .into_iter()
            .map(|p| FallbackEntry::new(Arc::from(p), None))
            .collect();
        Self::from_entries(entries)
    }

    pub fn from_entries(entries: Vec<FallbackEntry>) -> Self {
        Self {
            entries,
            tracker: Arc::new(CooldownTracker::new()),
            max_retries: MAX_RETRIES,
            initial_backoff_ms: INITIAL_BACKOFF_MS,
        }
    }

    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    pub fn with_initial_backoff_ms(mut self, ms: u64) -> Self {
        self.initial_backoff_ms = ms;
        self
    }

    pub fn with_circuit_threshold(self, _threshold: u32) -> Self {
        self
    }

    fn has_available_provider(&self) -> bool {
        self.entries
            .iter()
            .any(|e| !self.tracker.is_in_cooldown(e.provider.name()))
    }

    fn active_entry(&self) -> Option<&FallbackEntry> {
        self.entries
            .iter()
            .find(|e| !self.tracker.is_in_cooldown(e.provider.name()))
            .or_else(|| self.entries.first())
    }
}

#[async_trait]
impl Provider for ReliabilityChain {
    fn name(&self) -> &str {
        self.active_entry()
            .map(|e| e.provider.name())
            .unwrap_or("reliability_chain")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.active_entry()
            .map(|e| e.provider.capabilities())
            .unwrap_or_default()
    }

    fn model_capabilities(&self, model: &str) -> ProviderCapabilities {
        self.active_entry()
            .map(|e| e.provider.model_capabilities(e.effective_model(model)))
            .unwrap_or_default()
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

    /// Real streaming failover: retries and fails over on pre-first-byte errors
    /// (HTTP 429/5xx/timeouts), then wraps the live stream so mid-stream errors
    /// update the circuit breaker cleanly.
    async fn chat_stream(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatStream> {
        if !self.has_available_provider() {
            return Err(anyhow::anyhow!(
                "All {} provider(s) in the ReliabilityChain are currently in circuit-breaker cooldown.",
                self.entries.len()
            ));
        }

        let single_provider = self.entries.len() == 1;
        let mut last_err = anyhow::anyhow!("ReliabilityChain: no providers available");

        'provider_loop: for entry in &self.entries {
            let pname = entry.provider.name();
            if self.tracker.is_in_cooldown(pname) {
                let remaining = self.tracker.cooldown_remaining(pname);
                warn!(
                    provider = pname,
                    cooldown_remaining_secs = remaining.as_secs(),
                    "Skipping provider for stream — circuit open"
                );
                continue;
            }

            let effective_model = entry.effective_model(model);
            let mut backoff_ms = self.initial_backoff_ms;

            for attempt in 0..=self.max_retries {
                if attempt > 0 {
                    let sleep_ms = jittered_ms(backoff_ms.min(MAX_BACKOFF_MS));
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    backoff_ms = backoff_ms.saturating_mul(BACKOFF_MULTIPLIER);
                }

                match entry
                    .provider
                    .chat_stream(req.clone(), tools, effective_model, temp)
                    .await
                {
                    Ok(mut inner_stream) => {
                        let tracker = Arc::clone(&self.tracker);
                        let provider_name = pname.to_string();
                        let wrapped = async_stream::stream! {
                            let mut succeeded = false;
                            while let Some(item) = inner_stream.next().await {
                                match item {
                                    Ok(chunk) => {
                                        if matches!(chunk, StreamChunk::Done(_)) {
                                            succeeded = true;
                                        }
                                        yield Ok(chunk);
                                    }
                                    Err(e) => {
                                        let kind = classify_error(&e);
                                        if kind.counts_as_circuit_failure() {
                                            tracker.record_failure(&provider_name);
                                        }
                                        yield Err(e);
                                        return;
                                    }
                                }
                            }
                            if succeeded {
                                tracker.record_success(&provider_name);
                            }
                        };
                        return Ok(Box::pin(wrapped));
                    }
                    Err(e) => {
                        let kind = classify_error(&e);
                        match kind {
                            ProviderErrorKind::AuthError | ProviderErrorKind::BadRequest => {
                                warn!(provider = pname, error_kind = %kind, "Non-retryable stream error — skipping");
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::RateLimit => {
                                let retry_after = e
                                    .downcast_ref::<ProviderError>()
                                    .and_then(|pe| pe.retry_after_secs);
                                if single_provider
                                    && attempt < self.max_retries
                                    && let Some(secs) = retry_after
                                    && secs <= MAX_INLINE_RETRY_AFTER_SECS
                                {
                                    warn!(
                                        provider = pname,
                                        retry_after_secs = secs,
                                        "Single-provider 429 — sleeping Retry-After before retry"
                                    );
                                    tokio::time::sleep(Duration::from_secs(secs)).await;
                                    last_err = e;
                                    continue;
                                }
                                self.tracker
                                    .record_failure_with_min_cooldown(pname, retry_after);
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::Billing => {
                                self.tracker.record_failure(pname);
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::ServerError
                            | ProviderErrorKind::Timeout
                            | ProviderErrorKind::Unknown => {
                                warn!(provider = pname, attempt, error_kind = %kind, "Retryable stream open error");
                                last_err = e;
                            }
                        }
                    }
                }
            }

            self.tracker.record_failure(pname);
        }

        Err(last_err)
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
        if let Some(entry) = self.active_entry() {
            entry.provider.warmup().await
        } else {
            Ok(())
        }
    }

    async fn list_models(&self) -> Result<Option<Vec<String>>> {
        if let Some(entry) = self.active_entry() {
            entry.provider.list_models().await
        } else {
            Ok(None)
        }
    }
}

impl ReliabilityChain {
    async fn chat_inner(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        if !self.has_available_provider() {
            return Err(anyhow::anyhow!(
                "All {} provider(s) in the ReliabilityChain are currently in circuit-breaker \
                 cooldown. Please wait before retrying.",
                self.entries.len()
            ));
        }

        let single_provider = self.entries.len() == 1;
        let mut last_err = anyhow::anyhow!("ReliabilityChain: no providers available");

        'provider_loop: for entry in &self.entries {
            let pname = entry.provider.name();
            if self.tracker.is_in_cooldown(pname) {
                let remaining = self.tracker.cooldown_remaining(pname);
                warn!(
                    provider = pname,
                    cooldown_remaining_secs = remaining.as_secs(),
                    "Skipping — circuit open (in cooldown)"
                );
                continue;
            }

            let effective_model = entry.effective_model(model);
            let mut backoff_ms = self.initial_backoff_ms;

            for attempt in 0..=self.max_retries {
                if attempt > 0 {
                    let sleep_ms = jittered_ms(backoff_ms.min(MAX_BACKOFF_MS));
                    debug!(
                        provider = pname,
                        attempt, sleep_ms, "Jittered exponential backoff before retry"
                    );
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    backoff_ms = backoff_ms.saturating_mul(BACKOFF_MULTIPLIER);
                }

                match entry
                    .provider
                    .chat_with_tools(req.clone(), tools, effective_model, temp)
                    .await
                {
                    Ok(resp) => {
                        self.tracker.record_success(pname);
                        return Ok(resp);
                    }
                    Err(e) => {
                        let kind = classify_error(&e);
                        match kind {
                            ProviderErrorKind::AuthError | ProviderErrorKind::BadRequest => {
                                warn!(
                                    provider = pname,
                                    attempt,
                                    error_kind = %kind,
                                    error = %e,
                                    "Non-retryable error — skipping provider (not counting as circuit failure)"
                                );
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::RateLimit => {
                                let retry_after = e
                                    .downcast_ref::<ProviderError>()
                                    .and_then(|pe| pe.retry_after_secs);
                                if single_provider
                                    && attempt < self.max_retries
                                    && let Some(secs) = retry_after
                                    && secs <= MAX_INLINE_RETRY_AFTER_SECS
                                {
                                    warn!(
                                        provider = pname,
                                        retry_after_secs = secs,
                                        "Single-provider 429 — honoring Retry-After inline"
                                    );
                                    tokio::time::sleep(Duration::from_secs(secs)).await;
                                    last_err = e;
                                    continue;
                                }
                                self.tracker
                                    .record_failure_with_min_cooldown(pname, retry_after);
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::Billing => {
                                warn!(
                                    provider = pname,
                                    error = %e,
                                    "Billing error — switching to next provider"
                                );
                                self.tracker.record_failure(pname);
                                last_err = e;
                                continue 'provider_loop;
                            }
                            ProviderErrorKind::ServerError
                            | ProviderErrorKind::Timeout
                            | ProviderErrorKind::Unknown => {
                                warn!(
                                    provider = pname,
                                    attempt,
                                    max_retries = self.max_retries,
                                    error_kind = %kind,
                                    error = %e,
                                    "Retryable error — will backoff and retry"
                                );
                                last_err = e;
                            }
                        }
                    }
                }
            }

            self.tracker.record_failure(pname);
        }

        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProviderError;

    struct AlwaysErrorProvider {
        name: String,
        error_status: u16,
    }

    #[async_trait]
    impl Provider for AlwaysErrorProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                streaming: true,
                ..Default::default()
            }
        }
        async fn chat(
            &self,
            _req: ChatRequest<'_>,
            _model: &str,
            _temp: f64,
        ) -> Result<ChatResponse> {
            Err(anyhow::Error::new(ProviderError::from_status(
                self.error_status,
                "mock error",
                None,
            )))
        }
        async fn chat_stream(
            &self,
            _req: ChatRequest<'_>,
            _tools: &[ToolSpec],
            _model: &str,
            _temp: f64,
        ) -> Result<ChatStream> {
            Err(anyhow::Error::new(ProviderError::from_status(
                self.error_status,
                "mock stream error",
                None,
            )))
        }
        async fn chat_with_system(
            &self,
            _s: Option<&str>,
            _m: &str,
            _mo: &str,
            _t: f64,
        ) -> Result<String> {
            Err(anyhow::Error::new(ProviderError::from_status(
                self.error_status,
                "mock error",
                None,
            )))
        }
    }

    struct EchoModelProvider {
        name: String,
    }

    #[async_trait]
    impl Provider for EchoModelProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                streaming: true,
                ..Default::default()
            }
        }
        async fn chat(
            &self,
            _req: ChatRequest<'_>,
            model: &str,
            _temp: f64,
        ) -> Result<ChatResponse> {
            Ok(ChatResponse {
                content: format!("model={}", model),
                ..Default::default()
            })
        }
        async fn chat_stream(
            &self,
            _req: ChatRequest<'_>,
            _tools: &[ToolSpec],
            model: &str,
            _temp: f64,
        ) -> Result<ChatStream> {
            let text = format!("stream:{}", model);
            let resp = ChatResponse {
                content: text.clone(),
                ..Default::default()
            };
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::Delta(text)),
                Ok(StreamChunk::Done(resp)),
            ])))
        }
        async fn chat_with_system(
            &self,
            _s: Option<&str>,
            _m: &str,
            model: &str,
            _t: f64,
        ) -> Result<String> {
            Ok(format!("model={}", model))
        }
    }

    #[tokio::test]
    async fn stream_fails_over_with_model_override() {
        let chain = ReliabilityChain::from_entries(vec![
            FallbackEntry::new(
                Arc::new(AlwaysErrorProvider {
                    name: "p1".into(),
                    error_status: 503,
                }),
                None,
            ),
            FallbackEntry::new(
                Arc::new(EchoModelProvider { name: "p2".into() }),
                Some("gpt-4o".into()),
            ),
        ])
        .with_max_retries(0);

        let msgs = vec![ChatMessage::new("user", "hi")];
        let req = ChatRequest::new(&msgs, None);
        let mut stream = chain
            .chat_stream(req, &[], "claude-sonnet-4", 0.7)
            .await
            .unwrap();
        let mut deltas = String::new();
        let mut final_resp = None;
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                StreamChunk::Delta(d) => deltas.push_str(&d),
                StreamChunk::Done(r) => final_resp = Some(r),
                StreamChunk::ReasoningDelta(_) => {}
            }
        }
        assert_eq!(deltas, "stream:gpt-4o");
        assert_eq!(final_resp.unwrap().content, "stream:gpt-4o");
        assert!(chain.tracker.is_in_cooldown("p1"));
    }

    #[test]
    fn cooldown_formula_matches_exponential_schedule() {
        assert_eq!(CooldownTracker::calculate_cooldown(1).as_secs(), 60);
        assert_eq!(CooldownTracker::calculate_cooldown(2).as_secs(), 300);
        assert_eq!(CooldownTracker::calculate_cooldown(3).as_secs(), 1500);
        assert_eq!(CooldownTracker::calculate_cooldown(4).as_secs(), 3600);
    }

    #[tokio::test]
    async fn auth_and_404_errors_do_not_trip_circuit_breaker() {
        let chain = ReliabilityChain::new(vec![
            Box::new(AlwaysErrorProvider {
                name: "p1".into(),
                error_status: 404,
            }),
            Box::new(EchoModelProvider { name: "p2".into() }),
        ])
        .with_max_retries(2);

        let msgs = vec![ChatMessage::new("user", "hi")];
        let resp = chain
            .chat(ChatRequest::new(&msgs, None), "m", 0.5)
            .await
            .unwrap();
        assert_eq!(resp.content, "model=m");
        assert!(!chain.tracker.is_in_cooldown("p1"));
    }
}
