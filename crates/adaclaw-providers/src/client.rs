//! Shared HTTP client construction and header helpers for LLM providers.

use reqwest::Client;
use reqwest::header::HeaderMap;
use std::time::Duration;

/// Default connection establishment timeout.
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 15;

/// Default idle read timeout between streamed SSE chunks (or non-streaming response).
pub const DEFAULT_READ_TIMEOUT_SECS: u64 = 120;

/// Maximum `Retry-After` seconds we will honor before capping.
const MAX_RETRY_AFTER_SECS: u64 = 3_600;

/// Build a `reqwest::Client` configured with safe production timeouts so a
/// stalled upstream provider never hangs an agent session indefinitely.
pub fn build_http_client(timeout_secs: Option<u64>) -> Client {
    let read_secs = timeout_secs.unwrap_or(DEFAULT_READ_TIMEOUT_SECS).max(5);
    Client::builder()
        .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
        .read_timeout(Duration::from_secs(read_secs))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// Extract `Retry-After` seconds from HTTP response headers.
///
/// Supports integer seconds (e.g. `"30"`), fractional seconds (e.g. `"1.5"`),
/// and `x-ratelimit-reset-requests` millisecond/second formats where present.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    if let Some(val) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if let Ok(secs) = trimmed.parse::<u64>() {
            return Some(secs.min(MAX_RETRY_AFTER_SECS));
        }
        if let Ok(fsecs) = trimmed.parse::<f64>()
            && fsecs.is_finite()
            && fsecs >= 0.0
        {
            return Some((fsecs.ceil() as u64).min(MAX_RETRY_AFTER_SECS));
        }
    }
    if let Some(val) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok())
        && let Ok(ms) = val.trim().parse::<u64>()
    {
        return Some((ms.div_ceil(1000)).min(MAX_RETRY_AFTER_SECS));
    }
    None
}
