//! Standard OpenAI-Compatible API Endpoints:
//! - `GET /v1/models`
//! - `POST /v1/chat/completions` (both synchronous JSON and `stream: true` SSE)
//!
//! Enables drop-in compatibility with Open WebUI, Continue, Cursor, Python/JS
//! `openai` SDKs, and any OpenAI-compatible frontend.

use crate::routes::chat::{GuardedSseStream, ImageInput, validate_images};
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
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use uuid::Uuid;

const SYNC_TIMEOUT_SECS: u64 = 120;
const STREAM_IDLE_TIMEOUT_SECS: u64 = 300;

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn openai_error(status: StatusCode, message: impl Into<String>, err_type: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message.into(),
                "type": err_type,
                "param": null,
                "code": null
            }
        })),
    )
        .into_response()
}

// ── GET /v1/models ────────────────────────────────────────────────────────────

/// `GET /v1/models` — Returns configured AdaClaw agents in OpenAI list format.
pub async fn list_models(State(state): State<AppState>) -> impl IntoResponse {
    let created = unix_timestamp();
    let mut data: Vec<Value> = state
        .models
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": created,
                "owned_by": "adaclaw",
                "meta": {
                    "provider": m.provider,
                    "underlying_model": m.underlying_model,
                }
            })
        })
        .collect();

    // Always advertise a generic `"adaclaw"` alias pointing to the default agent.
    if !data.iter().any(|m| m["id"] == "adaclaw") {
        data.insert(
            0,
            json!({
                "id": "adaclaw",
                "object": "model",
                "created": created,
                "owned_by": "adaclaw",
            }),
        );
    }

    Json(json!({
        "object": "list",
        "data": data,
    }))
}

// ── POST /v1/chat/completions ─────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct OpenAiChatCompletionsRequest {
    #[serde(default)]
    pub model: String,
    pub messages: Vec<OpenAiInputMessage>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub max_completion_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiInputMessage {
    pub role: String,
    pub content: Value,
}

/// Extract text and base64 `data:` images from the latest user message (plus any
/// system override if supplied by the caller).
fn extract_latest_user_turn(
    messages: &[OpenAiInputMessage],
) -> Result<(String, Vec<ImageInput>), String> {
    let Some(last_user) = messages.iter().rev().find(|m| m.role == "user") else {
        return Err("messages must contain at least one message with role 'user'".to_string());
    };

    let mut text_parts: Vec<String> = Vec::new();
    let mut images: Vec<ImageInput> = Vec::new();

    match &last_user.content {
        Value::String(s) => {
            text_parts.push(s.clone());
        }
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = part["text"].as_str() {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("image_url") => {
                        let url_str = part["image_url"]["url"]
                            .as_str()
                            .or_else(|| part["image_url"].as_str())
                            .unwrap_or("");
                        if let Some(img) = parse_data_url_image(url_str) {
                            images.push(img);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let text = text_parts.join("\n");
    if text.trim().is_empty() && images.is_empty() {
        return Err("Latest user message has empty content".to_string());
    }
    validate_images(&images)?;
    Ok((text, images))
}

fn parse_data_url_image(url: &str) -> Option<ImageInput> {
    // Format: data:image/png;base64,iVBORw0KGgo...
    let rest = url.strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(',')?;
    let media_type = meta.split(';').next()?.trim();
    if media_type.is_empty() || b64.is_empty() {
        return None;
    }
    Some(ImageInput {
        media_type: media_type.to_string(),
        data_base64: b64.trim().to_string(),
    })
}

/// `POST /v1/chat/completions`
pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<OpenAiChatCompletionsRequest>>,
) -> Response {
    let req = match body {
        Some(Json(r)) => r,
        None => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "Invalid JSON body for /v1/chat/completions",
                "invalid_request_error",
            );
        }
    };

    let (user_text, images) = match extract_latest_user_turn(&req.messages) {
        Ok(v) => v,
        Err(err) => return openai_error(StatusCode::BAD_REQUEST, err, "invalid_request_error"),
    };

    let Some(inbound_tx) = state.inbound_tx.as_ref() else {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "AdaClaw agent bus is not connected",
            "server_error",
        );
    };

    // Derive session_id from `X-Session-Id` header, OpenAI `user` field, or a fresh UUID.
    let session_id = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| req.user.clone().filter(|u| !u.trim().is_empty()))
        .unwrap_or_else(|| format!("openai-{}", Uuid::new_v4()));

    let model_name = if req.model.trim().is_empty() {
        "adaclaw".to_string()
    } else {
        req.model.trim().to_string()
    };

    let mut metadata: HashMap<String, Value> = HashMap::new();
    // Route to a specific AdaClaw agent if `model` matches a registered agent ID.
    if model_name != "adaclaw" && state.models.iter().any(|m| m.id == model_name) {
        metadata.insert("agent".to_string(), json!(model_name));
    }
    if let Some(mt) = req.max_completion_tokens.or(req.max_tokens) {
        metadata.insert("max_tokens".to_string(), json!(mt));
    }
    if let Some(ref effort) = req.reasoning_effort {
        metadata.insert("reasoning_effort".to_string(), json!(effort));
    }
    if !images.is_empty() {
        let arr: Vec<Value> = images
            .iter()
            .map(|i| json!({"media_type": i.media_type, "data_base64": i.data_base64}))
            .collect();
        metadata.insert("images".to_string(), json!(arr));
    }

    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = unix_timestamp();

    // ── Streaming path (`stream: true`) ───────────────────────────────────────
    if req.stream {
        let stream_id = Uuid::new_v4().to_string();
        let (rx, _cancel) = state.register_stream(stream_id.clone());
        metadata.insert("stream_id".to_string(), json!(stream_id));

        let msg = InboundMessage {
            id: Uuid::new_v4(),
            channel: "openai_api".to_string(),
            session_id: session_id.clone(),
            sender_id: req.user.unwrap_or_else(|| "openai_client".to_string()),
            sender_name: "OpenAI Client".to_string(),
            content: MessageContent::Text(user_text),
            reply_to: None,
            metadata,
        };

        if let Err(e) = inbound_tx.send(msg).await {
            state.cleanup_stream(&stream_id);
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Failed to enqueue request: {}", e),
                "server_error",
            );
        }

        let raw_stream = openai_sse_stream(rx, completion_id, created, model_name);
        let guarded = GuardedSseStream::new(Box::pin(raw_stream), state, stream_id);

        let mut resp_headers = HeaderMap::new();
        if let Ok(hv) = HeaderValue::from_str(&session_id) {
            resp_headers.insert("x-session-id", hv);
        }

        return (
            resp_headers,
            Sse::new(guarded).keep_alive(KeepAlive::default()),
        )
            .into_response();
    }

    // ── Synchronous JSON path (`stream: false`) ───────────────────────────────
    let request_id = Uuid::new_v4().to_string();
    let reply_rx = state.register_reply(request_id.clone());
    metadata.insert("request_id".to_string(), json!(request_id));

    let msg = InboundMessage {
        id: Uuid::new_v4(),
        channel: "openai_api".to_string(),
        session_id: session_id.clone(),
        sender_id: req.user.unwrap_or_else(|| "openai_client".to_string()),
        sender_name: "OpenAI Client".to_string(),
        content: MessageContent::Text(user_text),
        reply_to: None,
        metadata,
    };

    if let Err(e) = inbound_tx.send(msg).await {
        state.cancel_reply(&request_id);
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Failed to enqueue request: {}", e),
            "server_error",
        );
    }

    match tokio::time::timeout(Duration::from_secs(SYNC_TIMEOUT_SECS), reply_rx).await {
        Ok(Ok(Ok(reply))) => {
            let mut message_obj = json!({
                "role": "assistant",
                "content": reply.content,
            });
            if let Some(rsn) = reply.reasoning_content {
                message_obj["reasoning_content"] = Value::String(rsn);
            }
            let usage_obj = reply
                .usage
                .map(|u| {
                    json!({
                        "prompt_tokens": u.prompt_tokens,
                        "completion_tokens": u.completion_tokens,
                        "total_tokens": u.total_tokens,
                        "prompt_tokens_details": {
                            "cached_tokens": u.cached_input_tokens
                        },
                        "completion_tokens_details": {
                            "reasoning_tokens": u.reasoning_tokens
                        }
                    })
                })
                .unwrap_or_else(|| {
                    json!({
                        "prompt_tokens": 0,
                        "completion_tokens": 0,
                        "total_tokens": 0
                    })
                });

            let mut resp_headers = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(&session_id) {
                resp_headers.insert("x-session-id", hv);
            }

            (
                StatusCode::OK,
                resp_headers,
                Json(json!({
                    "id": completion_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "message": message_obj,
                        "finish_reason": "stop"
                    }],
                    "usage": usage_obj,
                })),
            )
                .into_response()
        }
        Ok(Ok(Err(err_msg))) => openai_error(StatusCode::BAD_GATEWAY, err_msg, "server_error"),
        Ok(Err(_)) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Agent worker dropped reply channel",
            "server_error",
        ),
        Err(_) => {
            state.cancel_reply(&request_id);
            openai_error(
                StatusCode::GATEWAY_TIMEOUT,
                format!("Completion timed out after {}s", SYNC_TIMEOUT_SECS),
                "timeout_error",
            )
        }
    }
}

/// Emit standard OpenAI `chat.completion.chunk` SSE events ending with `data: [DONE]`.
fn openai_sse_stream(
    rx: mpsc::Receiver<StreamItem>,
    completion_id: String,
    created: u64,
    model: String,
) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    struct State {
        rx: Option<mpsc::Receiver<StreamItem>>,
        sent_role: bool,
        pending_done_marker: bool,
        completion_id: String,
        created: u64,
        model: String,
    }

    let init = State {
        rx: Some(rx),
        sent_role: false,
        pending_done_marker: false,
        completion_id,
        created,
        model,
    };

    futures_util::stream::unfold(init, |mut st| async move {
        if st.pending_done_marker {
            st.pending_done_marker = false;
            st.rx = None;
            return Some((Ok(Event::default().data("[DONE]")), st));
        }

        let mut rx = st.rx.take()?;

        // First chunk advertises `"role": "assistant"` per OpenAI SSE spec.
        if !st.sent_role {
            st.sent_role = true;
            st.rx = Some(rx);
            let payload = json!({
                "id": st.completion_id,
                "object": "chat.completion.chunk",
                "created": st.created,
                "model": st.model,
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": ""},
                    "finish_reason": null
                }]
            });
            return Some((Ok(Event::default().data(payload.to_string())), st));
        }

        match tokio::time::timeout(Duration::from_secs(STREAM_IDLE_TIMEOUT_SECS), rx.recv()).await {
            Ok(Some(StreamItem::Delta(text))) => {
                st.rx = Some(rx);
                let payload = json!({
                    "id": st.completion_id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": {"content": text},
                        "finish_reason": null
                    }]
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
            Ok(Some(StreamItem::ReasoningDelta(reasoning))) => {
                st.rx = Some(rx);
                let payload = json!({
                    "id": st.completion_id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": {"reasoning_content": reasoning},
                        "finish_reason": null
                    }]
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
            Ok(Some(StreamItem::Usage(u))) => {
                st.rx = Some(rx);
                let payload = json!({
                    "id": st.completion_id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [],
                    "usage": {
                        "prompt_tokens": u.prompt_tokens,
                        "completion_tokens": u.completion_tokens,
                        "total_tokens": u.total_tokens,
                        "prompt_tokens_details": {
                            "cached_tokens": u.cached_input_tokens
                        },
                        "completion_tokens_details": {
                            "reasoning_tokens": u.reasoning_tokens
                        }
                    }
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
            Ok(Some(StreamItem::Done)) => {
                st.pending_done_marker = true;
                let payload = json!({
                    "id": st.completion_id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }]
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
            Ok(Some(StreamItem::Error(err))) => {
                let payload = json!({
                    "error": {
                        "message": err,
                        "type": "server_error"
                    }
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
            Ok(None) => None,
            Err(_) => {
                let payload = json!({
                    "error": {
                        "message": format!("Stream timed out after {}s", STREAM_IDLE_TIMEOUT_SECS),
                        "type": "timeout_error"
                    }
                });
                Some((Ok(Event::default().data(payload.to_string())), st))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_multimodal_openai_user_turn() {
        let msgs = vec![
            OpenAiInputMessage {
                role: "system".into(),
                content: json!("be helpful"),
            },
            OpenAiInputMessage {
                role: "user".into(),
                content: json!([
                    {"type": "text", "text": "describe this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}
                ]),
            },
        ];
        let (text, imgs) = extract_latest_user_turn(&msgs).unwrap();
        assert_eq!(text, "describe this");
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].media_type, "image/png");
        assert_eq!(imgs[0].data_base64, "QUJD");
    }
}
