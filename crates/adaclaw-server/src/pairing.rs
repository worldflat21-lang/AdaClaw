//! Secure Pairing Flow (fixes public secret leakage in `GET /pair`).
//!
//! Security model:
//! - The 6-digit pairing code is generated locally by the daemon (printed to
//!   the local operator console) via [`PairingState::generate_new`].
//! - `GET /pair` NEVER reveals the pairing code over HTTP; it only reports
//!   whether pairing is active and how to exchange a code.
//! - `POST /v1/pair/exchange` verifies the 6-digit code in constant time
//!   (`subtle::ConstantTimeEq`), enforces a strict **5-attempt lockout**,
//!   consumes the code on success, and issues a cryptographically random
//!   256-bit Bearer token valid for protected `/v1/*` routes.

use crate::middleware::ct_eq;
use crate::state::AppState;
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Deserialize;
use serde_json::json;
use std::time::{Duration, Instant};

const PAIRING_TTL: Duration = Duration::from_secs(600);
const MAX_PAIRING_ATTEMPTS: u32 = 5;

pub struct PairingState {
    code: Option<String>,
    generated_at: Option<Instant>,
    failed_attempts: u32,
    issued_tokens: Vec<String>,
}

impl Default for PairingState {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingState {
    pub fn new() -> Self {
        Self {
            code: None,
            generated_at: None,
            failed_attempts: 0,
            issued_tokens: Vec::new(),
        }
    }

    pub fn current_valid(&self) -> Option<&str> {
        if self.failed_attempts >= MAX_PAIRING_ATTEMPTS {
            return None;
        }
        let code = self.code.as_deref()?;
        let at = self.generated_at?;
        if at.elapsed() < PAIRING_TTL {
            Some(code)
        } else {
            None
        }
    }

    /// Generate a fresh 6-digit pairing code locally (resets attempt counter).
    pub fn generate_new(&mut self) -> String {
        let code = generate_secure_code();
        self.code = Some(code.clone());
        self.generated_at = Some(Instant::now());
        self.failed_attempts = 0;
        code
    }

    /// Verify and consume the pairing code. On 5 failed attempts the active
    /// code is invalidated to prevent online brute-forcing of 6 digits.
    pub fn exchange(&mut self, candidate: &str) -> Result<String, &'static str> {
        if self.failed_attempts >= MAX_PAIRING_ATTEMPTS {
            self.code = None;
            return Err("Pairing locked after too many failed attempts");
        }
        let Some(expected) = self.current_valid().map(str::to_string) else {
            return Err("No active pairing code (expired or already used)");
        };
        if ct_eq(expected.as_bytes(), candidate.trim().as_bytes()) {
            self.code = None;
            self.generated_at = None;
            self.failed_attempts = 0;
            let token = generate_bearer_token();
            self.issued_tokens.push(token.clone());
            Ok(token)
        } else {
            self.failed_attempts += 1;
            if self.failed_attempts >= MAX_PAIRING_ATTEMPTS {
                self.code = None;
                self.generated_at = None;
                return Err("Pairing code invalidated after 5 failed attempts");
            }
            Err("Invalid pairing code")
        }
    }

    pub fn has_issued_tokens(&self) -> bool {
        !self.issued_tokens.is_empty()
    }

    pub fn verify_issued_token(&self, candidate: &str) -> bool {
        self.issued_tokens
            .iter()
            .any(|t| ct_eq(t.as_bytes(), candidate.as_bytes()))
    }
}

pub fn generate_pairing_code() -> String {
    generate_secure_code()
}

fn generate_secure_code() -> String {
    let range = 900_000u32;
    loop {
        let mut buf = [0u8; 4];
        OsRng.fill_bytes(&mut buf);
        let n = u32::from_be_bytes(buf);
        if n < u32::MAX - (u32::MAX % range) {
            return format!("{}", 100_000 + (n % range));
        }
    }
}

fn generate_bearer_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("ada_{}", hex::encode(bytes))
}

// ── HTTP Handlers ─────────────────────────────────────────────────────────────

/// `GET /pair` — Safe status endpoint (never leaks the pairing secret over HTTP).
pub async fn pair_status(State(state): State<AppState>) -> impl IntoResponse {
    let active = {
        let guard = state.pairing.lock().unwrap_or_else(|e| e.into_inner());
        guard.current_valid().is_some()
    };
    Json(json!({
        "pairing_active": active,
        "exchange_endpoint": "/v1/pair/exchange",
        "instructions": "Obtain the 6-digit pairing code from the local AdaClaw daemon console and POST {\"pairing_code\": \"...\"} to /v1/pair/exchange."
    }))
}

#[derive(Deserialize)]
pub struct PairExchangeRequest {
    pub pairing_code: String,
}

/// `POST /v1/pair/exchange` — Exchange a valid 6-digit pairing code for a Bearer token.
pub async fn pair_exchange(
    State(state): State<AppState>,
    Json(req): Json<PairExchangeRequest>,
) -> impl IntoResponse {
    let result = {
        let mut guard = state.pairing.lock().unwrap_or_else(|e| e.into_inner());
        guard.exchange(&req.pairing_code)
    };
    match result {
        Ok(token) => (
            StatusCode::OK,
            Json(json!({
                "bearer_token": token,
                "token_type": "Bearer",
            })),
        ),
        Err(reason) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": reason,
            })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_exchange_locks_out_after_5_failures() {
        let mut st = PairingState::new();
        let code = st.generate_new();
        for _ in 0..5 {
            assert!(st.exchange("000000").is_err());
        }
        // Even the real code is now invalidated
        assert!(st.exchange(&code).is_err());
    }

    #[test]
    fn pairing_exchange_issues_verifiable_token_once() {
        let mut st = PairingState::new();
        let code = st.generate_new();
        let token = st.exchange(&code).expect("valid code must succeed");
        assert!(token.starts_with("ada_"));
        assert!(st.verify_issued_token(&token));
        // Replay fails
        assert!(st.exchange(&code).is_err());
    }
}
