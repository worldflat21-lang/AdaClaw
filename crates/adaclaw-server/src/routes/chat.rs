//! `POST /v1/chat` and `POST /v1/chat/stream` — Hardened Gateway REST + SSE endpoints.
//!
//! Improvements over v0.1:
//! - Uses Axum `State<AppState>` (eliminates global `OnceLock` singletons)
//! - Per-request `oneshot` reply routing (eliminates `broadcast` scan, `Lagged` stalls, and same-session races)
//! - Bounded SSE channels + `StreamDropGuard` firing `CancellationToken` on client disconnect (zero leaks!)
//! - Honors `req.agent` via `metadata["agent"]`, validates image count/size, returns `X-Session-Id` header

use crate::state::{AppState, StreamItem};
use adaclaw_core::channel::{InboundMessage, MessageContent};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use uuid::Uuid;

const MAX_IMAGES_PER_REQUEST: usize = 8;
const MAX_IMAGE_BASE64_BYTES: usize = 10 * 1024 * 1024; // 10 MiB per image
const SYNC_CHAT_TIMEOUT_SECS: u64 = 120;
const STREAM_IDLE_TIMEOUT_SECS: u64 = 300;

#[derive(Deserialize)]
pub struct ChatRequest {
    pub message: String,
    pub session_id: Option<String>,
    pub agent: Option<String>,
    #[serde(default)]
    pub images: Vec<ImageInput>,
}

#[derive(Deserialize, Clone)]
pub struct ImageInput {
    pub media_type: String,
    pub data_base64: String,
}

#[derive(Serialize)]
pub struct ChatResponse {
    pub response: String,
    pub session_id: String,
}

pub(crate) fn validate_images(images: &[ImageInput]) -> Result<(), String> {
    if images.len() > MAX_IMAGES_PER_REQUEST {
        return Err(format!(
            "Too many images: {} (max {})",
            images.len(),
            MAX_IMAGES_PER_REQUEST
        ));
    }
    for (i, img) in images.iter().enumerate() {
        if img.data_base64.len() > MAX_IMAGE_BASE64_BYTES {
            return Err(format!(
                "Image {} exceeds maximum size ({} bytes)",
                i, MAX_IMAGE_BASE64_BYTES
            ));
        }
    }
    Ok(())
}

/// Drop guard that guarantees `AppState::cleanup_stream` runs whenever an SSE
/// client disconnects or finishes, cancelling in-flight LLM/tool work and
/// preventing `STREAMS` map leaks.
pub(crate) struct GuardedSseStream<S> {
    inner: S,
    state: AppState,
    stream_id: String,
}

impl<S> GuardedSseStream<S> {
    pub fn new(inner: S, state: AppState, stream_id: String) -> Self {
        Self {
            inner,
            state,
            stream_id,
        }
    }
}

impl<S: Stream + Unpin> Stream for GuardedSseStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl<S> Drop for GuardedSseStream<S> {
    fn drop(&mut self) {
        self.state.cleanup_stream(&self.stream_id);
    }
}

/// `POST /v1/chat` — Synchronous REST chat via per-request `oneshot` channel.
pub async fn chat(State(state): State<AppState>, body: Option<Json<ChatRequest>>) -> Response {
    let req = match body {
        Some(Json(r)) => r,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Request body must be valid JSON with 'message' field"})),
            )
                .into_response();
        }
    };

    if req.message.trim().is_empty() && req.images.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "provide a non-empty 'message' and/or 'images'"})),
        )
            .into_response();
    }

    if let Err(err) = validate_images(&req.images) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }

    let Some(inbound_tx) = state.inbound_tx.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Agent bus not connected — daemon not running"})),
        )
            .into_response();
    };

    let session_id = req
        .session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let request_id = Uuid::new_v4().to_string();

    // Register per-request oneshot reply slot BEFORE sending to bus.
    let reply_rx = state.register_reply(request_id.clone());

    let mut metadata: HashMap<String, serde_json::Value> = HashMap::new();
    metadata.insert("request_id".to_string(), json!(request_id));
    if let Some(agent) = req.agent.filter(|a| !a.trim().is_empty()) {
        metadata.insert("agent".to_string(), json!(agent));
    }
    if !req.images.is_empty() {
        let arr: Vec<serde_json::Value> = req
            .images
            .iter()
            .map(|i| json!({"media_type": i.media_type, "data_base64": i.data_base64}))
            .collect();
        metadata.insert("images".to_string(), json!(arr));
    }

    let msg = InboundMessage {
        id: Uuid::new_v4(),
        channel: "gateway".to_string(),
        session_id: session_id.clone(),
        sender_id: "gateway_api".to_string(),
        sender_name: "Gateway".to_string(),
        content: MessageContent::Text(req.message),
        reply_to: None,
        metadata,
    };

    if let Err(e) = inbound_tx.send(msg).await {
        state.cancel_reply(&request_id);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": format!("Failed to send to agent bus: {}", e)})),
        )
            .into_response();
    }

    match tokio::time::timeout(Duration::from_secs(SYNC_CHAT_TIMEOUT_SECS), reply_rx).await {
        Ok(Ok(Ok(reply))) => (
            StatusCode::OK,
            Json(json!({
                "response": reply.content,
                "reasoning_content": reply.reasoning_content,
                "usage": reply.usage,
                "session_id": session_id,
            })),
        )
            .into_response(),
        Ok(Ok(Err(err_msg))) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": err_msg, "session_id": session_id})),
        )
            .into_response(),
        Ok(Err(_closed)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Agent worker dropped reply channel"})),
        )
            .into_response(),
        Err(_timeout) => {
            state.cancel_reply(&request_id);
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({
                    "error": format!("Request timed out after {}s", SYNC_CHAT_TIMEOUT_SECS),
                    "session_id": session_id,
                })),
            )
                .into_response()
        }
    }
}

/// `POST /v1/chat/stream` — Bounded, disconnect-safe SSE streaming endpoint.
///
/// Returns `X-Session-Id` header so clients can continue the conversation.
pub async fn chat_stream(
    State(state): State<AppState>,
    body: Option<Json<ChatRequest>>,
) -> Response {
    let req = match body {
        Some(Json(r)) => r,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Request body must be valid JSON with 'message' field"})),
            )
                .into_response();
        }
    };

    if req.message.trim().is_empty() && req.images.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "provide a non-empty 'message' and/or 'images'"})),
        )
            .into_response();
    }

    if let Err(err) = validate_images(&req.images) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }

    let Some(inbound_tx) = state.inbound_tx.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Agent bus not connected — daemon not running"})),
        )
            .into_response();
    };

    let session_id = req
        .session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let stream_id = Uuid::new_v4().to_string();

    let (rx, _cancel) = state.register_stream(stream_id.clone());

    let mut metadata: HashMap<String, serde_json::Value> = HashMap::new();
    metadata.insert("stream_id".to_string(), json!(stream_id));
    if let Some(agent) = req.agent.filter(|a| !a.trim().is_empty()) {
        metadata.insert("agent".to_string(), json!(agent));
    }
    if !req.images.is_empty() {
        let arr: Vec<serde_json::Value> = req
            .images
            .iter()
            .map(|i| json!({"media_type": i.media_type, "data_base64": i.data_base64}))
            .collect();
        metadata.insert("images".to_string(), json!(arr));
    }

    let msg = InboundMessage {
        id: Uuid::new_v4(),
        channel: "gateway".to_string(),
        session_id: session_id.clone(),
        sender_id: "gateway_api".to_string(),
        sender_name: "Gateway".to_string(),
        content: MessageContent::Text(req.message),
        reply_to: None,
        metadata,
    };

    if let Err(e) = inbound_tx.send(msg).await {
        state.cleanup_stream(&stream_id);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": format!("Failed to send to agent bus: {}", e)})),
        )
            .into_response();
    }

    let raw_stream = sse_event_stream(rx);
    let guarded = GuardedSseStream::new(Box::pin(raw_stream), state, stream_id);

    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&session_id) {
        headers.insert("x-session-id", hv);
    }

    (headers, Sse::new(guarded).keep_alive(KeepAlive::default())).into_response()
}

fn sse_event_stream(
    rx: mpsc::Receiver<StreamItem>,
) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    futures_util::stream::unfold(Some(rx), |maybe_rx| async move {
        let mut rx = maybe_rx?;
        match tokio::time::timeout(Duration::from_secs(STREAM_IDLE_TIMEOUT_SECS), rx.recv()).await {
            Ok(Some(item)) => {
                let (ev, keep_going) = match item {
                    StreamItem::Delta(t) => (Event::default().data(t), true),
                    StreamItem::ReasoningDelta(r) => {
                        (Event::default().event("reasoning").data(r), true)
                    }
                    StreamItem::Usage(u) => (
                        Event::default()
                            .event("usage")
                            .data(serde_json::to_string(&u).unwrap_or_default()),
                        true,
                    ),
                    StreamItem::Done => (Event::default().event("done").data("[DONE]"), false),
                    StreamItem::Error(e) => (Event::default().event("error").data(e), false),
                };
                Some((Ok(ev), if keep_going { Some(rx) } else { None }))
            }
            Ok(None) => None,
            Err(_timeout) => {
                let ev = Event::default().event("error").data(format!(
                    "Stream timed out after {}s",
                    STREAM_IDLE_TIMEOUT_SECS
                ));
                Some((Ok(ev), None))
            }
        }
    })
}
