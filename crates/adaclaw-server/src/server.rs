use anyhow::Result;
use axum::{
    Router, middleware,
    routing::{get, post},
};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::middleware::require_auth;
use crate::routes::whatsapp::WhatsAppRouteState;
use crate::state::AppState;

/// Hard HTTP request body limit (16 MiB — accommodates base64 vision images while blocking OOM).
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Start the Gateway HTTP server with full [`AppState`], `tower-http` middleware
/// (body limit, tracing, optional CORS), and graceful shutdown on `state.shutdown_cancel`.
pub async fn start_server_with_state(
    addr: SocketAddr,
    state: AppState,
    whatsapp: Option<WhatsAppRouteState>,
) -> Result<()> {
    let shutdown = state.shutdown_cancel.clone();
    let app = build_router_with_state(state, whatsapp);

    info!("Starting gateway server on {}", addr);
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
            info!("Gateway HTTP server shutting down gracefully");
        })
        .await?;
    Ok(())
}

/// Build the Axum Router backed by [`AppState`].
///
/// Protected routes (require Bearer token or exchanged pairing token):
/// - `POST /v1/chat`
/// - `POST /v1/chat/stream`
/// - `POST /v1/chat/completions` (OpenAI-compatible, sync + SSE streaming)
/// - `GET  /v1/models`           (OpenAI-compatible model catalog)
/// - `POST /v1/stop`             (Real `EstopController` + optional OTP & shutdown)
///
/// Public routes:
/// - `GET  /v1/status`
/// - `GET  /pair`                (safe status only — never leaks code)
/// - `POST /v1/pair/exchange`    (5-attempt-limited pairing code → Bearer token)
/// - `GET  /metrics`
/// - `GET/POST /whatsapp`        (optional HMAC-verified webhook)
pub fn build_router_with_state(state: AppState, whatsapp: Option<WhatsAppRouteState>) -> Router {
    let cors_enabled = state.cors_enabled;

    let protected = Router::new()
        .route("/v1/chat", post(crate::routes::chat::chat))
        .route("/v1/chat/stream", post(crate::routes::chat::chat_stream))
        .route(
            "/v1/chat/completions",
            post(crate::routes::openai::chat_completions),
        )
        .route("/v1/models", get(crate::routes::openai::list_models))
        .route("/v1/stop", post(crate::routes::stop::stop))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let mut app = Router::new()
        .route("/v1/status", get(crate::routes::status::status))
        .route("/pair", get(crate::pairing::pair_status))
        .route("/v1/pair/exchange", post(crate::pairing::pair_exchange))
        .route("/metrics", get(crate::routes::metrics::metrics))
        .merge(protected)
        .with_state(state);

    if let Some(wa_state) = whatsapp {
        let wa_router = Router::new()
            .route(
                "/whatsapp",
                get(crate::routes::whatsapp::whatsapp_verify)
                    .post(crate::routes::whatsapp::whatsapp_receive),
            )
            .with_state(wa_state);
        app = app.merge(wa_router);
        info!("WhatsApp routes mounted at /whatsapp (gateway mode)");
    }

    app = app
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(TraceLayer::new_for_http());

    if cors_enabled {
        app = app.layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        );
    }

    app
}

/// Convenience helper for standalone server startup with default `AppState`.
pub async fn start_server(addr: SocketAddr) -> Result<()> {
    start_server_with_state(addr, AppState::default(), None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DirectReply, ModelInfo, StreamItem};
    use adaclaw_core::channel::InboundMessage;
    use adaclaw_core::provider::Usage;
    use adaclaw_security::estop::EstopController;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    async fn spawn_test_server(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = state.shutdown_cancel.clone();
        let app = build_router_with_state(state, None);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown.cancelled().await;
                })
                .await;
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn pairing_auth_models_openai_completions_and_stop_work_end_to_end() {
        let (inbound_tx, mut inbound_rx) = mpsc::channel::<InboundMessage>(16);
        let estop = Arc::new(EstopController::new_in_memory());
        let state = AppState {
            require_auth_strict: true,
            inbound_tx: Some(inbound_tx),
            estop: Some(estop.clone()),
            models: Arc::new(vec![ModelInfo {
                id: "assistant".to_string(),
                provider: "openai".to_string(),
                underlying_model: "gpt-4o".to_string(),
            }]),
            ..Default::default()
        };
        let pair_code = state.pairing.lock().unwrap().generate_new();

        // Spawn a mock daemon dispatcher consuming inbound messages and answering
        // both sync (request_id) and SSE streaming (stream_id) OpenAI requests.
        let dispatcher_state = state.clone();
        let dispatcher = tokio::spawn(async move {
            while let Some(msg) = inbound_rx.recv().await {
                if let Some(stream_id) = msg.metadata.get("stream_id").and_then(|v| v.as_str()) {
                    dispatcher_state
                        .push_stream(stream_id, StreamItem::ReasoningDelta("thinking...".into()));
                    dispatcher_state.push_stream(stream_id, StreamItem::Delta("Hello ".into()));
                    dispatcher_state.push_stream(stream_id, StreamItem::Delta("world!".into()));
                    dispatcher_state.push_stream(
                        stream_id,
                        StreamItem::Usage(Usage {
                            prompt_tokens: 10,
                            completion_tokens: 5,
                            total_tokens: 15,
                            ..Default::default()
                        }),
                    );
                    dispatcher_state.push_stream(stream_id, StreamItem::Done);
                } else if let Some(req_id) = msg.metadata.get("request_id").and_then(|v| v.as_str())
                {
                    dispatcher_state.resolve_reply(
                        req_id,
                        Ok(DirectReply {
                            content: "Sync answer".to_string(),
                            reasoning_content: None,
                            usage: Some(Usage {
                                prompt_tokens: 8,
                                completion_tokens: 4,
                                total_tokens: 12,
                                ..Default::default()
                            }),
                        }),
                    );
                }
            }
        });

        let (addr, server_handle) = spawn_test_server(state.clone()).await;
        let base = format!("http://{}", addr);
        let client = reqwest::Client::new();

        // 1. GET /pair never leaks the pairing code
        let pair_res: serde_json::Value = client
            .get(format!("{}/pair", base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pair_res["pairing_active"], true);
        assert!(pair_res.get("code").is_none());
        assert!(pair_res.get("pairing_code").is_none());

        // 2. Unauthenticated request to /v1/models is rejected (401)
        let unauth = client
            .get(format!("{}/v1/models", base))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 3. Exchange pairing code for a real Bearer token
        let exch: serde_json::Value = client
            .post(format!("{}/v1/pair/exchange", base))
            .json(&serde_json::json!({ "pairing_code": pair_code }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = exch["bearer_token"]
            .as_str()
            .expect("token should be issued");

        // 4. GET /v1/models with Bearer token returns OpenAI model catalog
        let models: serde_json::Value = client
            .get(format!("{}/v1/models", base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(models["object"], "list");
        let model_ids: Vec<&str> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(
            model_ids.contains(&"assistant"),
            "got models: {:?}",
            model_ids
        );

        // 5. POST /v1/chat/completions (sync JSON)
        let sync_res: serde_json::Value = client
            .post(format!("{}/v1/chat/completions", base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "model": "assistant",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sync_res["object"], "chat.completion");
        assert_eq!(sync_res["choices"][0]["message"]["content"], "Sync answer");
        assert_eq!(sync_res["usage"]["total_tokens"], 12);

        // 6. POST /v1/chat/completions (SSE streaming)
        let sse_body = client
            .post(format!("{}/v1/chat/completions", base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "model": "assistant",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(sse_body.contains("chat.completion.chunk"));
        assert!(sse_body.contains("thinking..."));
        assert!(sse_body.contains("Hello "));
        assert!(sse_body.contains("world!"));
        assert!(sse_body.contains("[DONE]"));

        // 7. POST /v1/stop engages real EstopController and clear=true disengages it
        let stop_res = client
            .post(format!("{}/v1/stop", base))
            .bearer_auth(token)
            .json(&serde_json::json!({ "level": "kill_all", "reason": "integration test" }))
            .send()
            .await
            .unwrap();
        assert_eq!(stop_res.status(), reqwest::StatusCode::OK);
        assert!(estop.is_killed());

        let clear_res = client
            .post(format!("{}/v1/stop", base))
            .bearer_auth(token)
            .json(&serde_json::json!({ "clear": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(clear_res.status(), reqwest::StatusCode::OK);
        assert!(!estop.is_killed());

        // 8. Graceful shutdown via shutdown_cancel
        state.shutdown_cancel.cancel();
        let _ = server_handle.await;
        dispatcher.abort();
    }
}
