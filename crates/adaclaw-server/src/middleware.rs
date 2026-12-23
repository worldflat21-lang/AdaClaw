//! Gateway Bearer Token authentication middleware.
//!
//! Upgrades:
//! - Uses `State<AppState>` (no write-once global `OnceLock`)
//! - Uses real `subtle::ConstantTimeEq`
//! - RFC 9110 case-insensitive `Bearer ` scheme parsing
//! - Supports exchanged pairing session tokens in addition to static `bearer_token`
//! - Fail-closed when `require_auth_strict == true` (non-loopback bind without token)

use crate::state::AppState;
use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

/// Constant-time comparison using `subtle::ConstantTimeEq`.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Extract Bearer token case-insensitively per RFC 9110.
fn extract_bearer(req: &Request) -> Option<&str> {
    let raw = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = raw.splitn(2, ' ');
    let scheme = parts.next()?.trim();
    let token = parts.next()?.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

/// Axum middleware enforcing Bearer authentication via `State<AppState>`.
pub async fn require_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let configured = state
        .bearer_token
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    let has_exchanged_tokens = {
        let pairing = state.pairing.lock().unwrap_or_else(|e| e.into_inner());
        pairing.has_issued_tokens()
    };

    // If neither static bearer_token nor issued pairing tokens exist:
    // - Fail-closed when bound to non-loopback (`require_auth_strict == true`)
    // - Allow loopback-only local dev when `require_auth_strict == false`
    if configured.is_none() && !has_exchanged_tokens {
        if state.require_auth_strict {
            return (
                StatusCode::UNAUTHORIZED,
                [("WWW-Authenticate", "Bearer realm=\"AdaClaw Gateway\"")],
                "Unauthorized: gateway requires bearer_token or pairing on non-loopback binds",
            )
                .into_response();
        }
        return next.run(req).await;
    }

    let Some(provided) = extract_bearer(&req) else {
        return (
            StatusCode::UNAUTHORIZED,
            [("WWW-Authenticate", "Bearer realm=\"AdaClaw Gateway\"")],
            "Unauthorized: missing Bearer token",
        )
            .into_response();
    };

    // 1. Check static bearer token
    if let Some(ref expected) = configured
        && ct_eq(provided.as_bytes(), expected.as_bytes())
    {
        return next.run(req).await;
    }

    // 2. Check exchanged pairing session tokens
    let valid_pairing_token = {
        let pairing = state.pairing.lock().unwrap_or_else(|e| e.into_inner());
        pairing.verify_issued_token(provided)
    };
    if valid_pairing_token {
        return next.run(req).await;
    }

    (
        StatusCode::UNAUTHORIZED,
        [("WWW-Authenticate", "Bearer realm=\"AdaClaw Gateway\"")],
        "Unauthorized: invalid Bearer token",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ct_eq() {
        assert!(ct_eq(b"secret-abc", b"secret-abc"));
        assert!(!ct_eq(b"secret-abc", b"secret-xyz"));
        assert!(!ct_eq(b"short", b"much-longer"));
    }
}
