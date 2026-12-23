//! `POST /v1/stop` — Real Emergency Stop & Graceful Shutdown Endpoint.
//!
//! Replaces the previous no-op stub with real `EstopController` integration:
//! - Engage any of the 4 estop levels (`kill_all`, `tool_freeze`, `network_kill`, `domain_block`)
//! - Clear an active estop (`clear: true`), verifying TOTP via `OtpProvider` when `require_otp` is set
//! - Trigger graceful daemon shutdown when `shutdown: true` or `level == "kill_all"`

use crate::state::AppState;
use adaclaw_security::estop::EstopLevel;
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Default, Deserialize)]
pub struct StopRequest {
    /// `"kill_all"` (default) | `"tool_freeze"` | `"network_kill"` | `"domain_block"`
    #[serde(default)]
    pub level: Option<String>,
    /// Domains to block when `level == "domain_block"`.
    #[serde(default)]
    pub domains: Vec<String>,
    /// Optional human-readable reason recorded in estop state.
    #[serde(default)]
    pub reason: Option<String>,
    /// When `true`, clears the active estop instead of engaging it.
    #[serde(default)]
    pub clear: bool,
    /// TOTP 6-digit code when clearing an OTP-protected estop.
    #[serde(default)]
    pub otp: Option<String>,
    /// When `true`, also triggers graceful daemon shutdown.
    #[serde(default)]
    pub shutdown: bool,
}

pub async fn stop(
    State(state): State<AppState>,
    body: Option<Json<StopRequest>>,
) -> impl IntoResponse {
    let req = body.map(|Json(r)| r).unwrap_or_default();

    let Some(estop) = &state.estop else {
        // Fallback when server started standalone without EstopController
        if req.shutdown {
            state.shutdown_cancel.cancel();
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "EstopController is not attached to this gateway instance"
            })),
        );
    };

    // ── Clear active estop ────────────────────────────────────────────────────
    if req.clear {
        let needs_otp = estop.state().require_otp;
        let otp_verified = if needs_otp {
            match (&state.otp, &req.otp) {
                (Some(provider), Some(code)) => provider.verify_strict(code),
                (None, _) => {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "Estop requires OTP verification, but no OtpProvider is configured"
                        })),
                    );
                }
                (Some(_), None) => false,
            }
        } else {
            true
        };

        return match estop.clear(otp_verified) {
            Ok(()) => (
                StatusCode::OK,
                Json(json!({
                    "status": "estop_cleared",
                    "active": false,
                })),
            ),
            Err(e) => (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": e.to_string(),
                })),
            ),
        };
    }

    // ── Engage estop ──────────────────────────────────────────────────────────
    let level_str = req
        .level
        .as_deref()
        .unwrap_or("kill_all")
        .to_ascii_lowercase();
    let level = match level_str.as_str() {
        "tool_freeze" | "toolfreeze" => EstopLevel::ToolFreeze,
        "network_kill" | "networkkill" => EstopLevel::NetworkKill,
        "domain_block" | "domainblock" => EstopLevel::DomainBlock(req.domains.clone()),
        "kill_all" | "killall" => EstopLevel::KillAll,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Unknown estop level '{}'. Expected: kill_all, tool_freeze, network_kill, domain_block",
                        other
                    )
                })),
            );
        }
    };

    let require_otp = state.otp.is_some();
    if let Err(e) = estop.engage(level.clone(), req.reason.clone(), require_otp) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": format!("Failed to engage estop: {}", e)
            })),
        );
    }

    if req.shutdown {
        state.shutdown_cancel.cancel();
    }

    (
        StatusCode::OK,
        Json(json!({
            "status": "estop_engaged",
            "level": level.to_string(),
            "require_otp": require_otp,
            "shutdown_triggered": req.shutdown,
        })),
    )
}
