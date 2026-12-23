//! Shared Gateway `AppState` — replaces scattered global `OnceLock` singletons
//! with clean, testable Axum state while keeping ergonomic daemon helpers.

use adaclaw_core::channel::{InboundMessage, OutboundMessage};
use adaclaw_core::provider::Usage;
use adaclaw_security::estop::EstopController;
use adaclaw_security::otp::OtpProvider;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// One item pushed to an in-flight SSE response (`/v1/chat/stream` or `/v1/chat/completions`).
#[derive(Debug, Clone)]
pub enum StreamItem {
    /// Incremental assistant text delta.
    Delta(String),
    /// Incremental reasoning / extended-thinking delta.
    ReasoningDelta(String),
    /// Token usage metadata (typically emitted right before `Done`).
    Usage(Usage),
    /// Terminal marker: the turn completed successfully.
    Done,
    /// Terminal marker: the turn failed.
    Error(String),
}

/// Complete non-streaming reply delivered through a per-request `oneshot` channel.
#[derive(Debug, Clone, Default)]
pub struct DirectReply {
    pub content: String,
    pub reasoning_content: Option<String>,
    pub usage: Option<Usage>,
}

/// Metadata advertised by `GET /v1/models`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub underlying_model: String,
}

/// Per-stream handle held in `AppState::streams` so the daemon can push deltas
/// AND inspect / obey client disconnect cancellation.
pub struct StreamSlot {
    pub tx: mpsc::Sender<StreamItem>,
    pub cancel: CancellationToken,
}

/// Type alias for pending synchronous HTTP reply slots.
pub type PendingReplyMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<DirectReply, String>>>>>;

/// Shared state injected into the Axum router via `Router::with_state`.
#[derive(Clone)]
pub struct AppState {
    pub bearer_token: Arc<RwLock<Option<String>>>,
    /// When `true` (e.g. non-loopback bind), requests without a valid token are
    /// always rejected even if `bearer_token` is unset (fail-closed).
    pub require_auth_strict: bool,
    pub inbound_tx: Option<mpsc::Sender<InboundMessage>>,
    pub outbound_tx: Option<broadcast::Sender<OutboundMessage>>,
    pub estop: Option<Arc<EstopController>>,
    pub otp: Option<Arc<OtpProvider>>,
    pub shutdown_cancel: CancellationToken,
    pub cors_enabled: bool,
    pub models: Arc<Vec<ModelInfo>>,
    pub pairing: Arc<Mutex<crate::pairing::PairingState>>,
    pub streams: Arc<Mutex<HashMap<String, StreamSlot>>>,
    pub pending_replies: PendingReplyMap,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            bearer_token: Arc::new(RwLock::new(None)),
            require_auth_strict: false,
            inbound_tx: None,
            outbound_tx: None,
            estop: None,
            otp: None,
            shutdown_cancel: CancellationToken::new(),
            cors_enabled: false,
            models: Arc::new(Vec::new()),
            pairing: Arc::new(Mutex::new(crate::pairing::PairingState::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            pending_replies: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl AppState {
    /// Register a new bounded stream slot and return `(rx, cancel)`.
    pub fn register_stream(
        &self,
        stream_id: String,
    ) -> (mpsc::Receiver<StreamItem>, CancellationToken) {
        let (tx, rx) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            stream_id,
            StreamSlot {
                tx,
                cancel: cancel.clone(),
            },
        );
        (rx, cancel)
    }

    /// Look up the cancellation token associated with an active `stream_id`.
    pub fn stream_cancel_token(&self, stream_id: &str) -> Option<CancellationToken> {
        let map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        map.get(stream_id).map(|s| s.cancel.clone())
    }

    /// Push a [`StreamItem`] to an active stream; removes the slot on terminal items.
    pub fn push_stream(&self, stream_id: &str, item: StreamItem) {
        let tx = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            match item {
                StreamItem::Done | StreamItem::Error(_) => map.remove(stream_id).map(|s| s.tx),
                _ => map.get(stream_id).map(|s| s.tx.clone()),
            }
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(item);
        }
    }

    /// Remove and cancel a stream slot (called automatically on SSE client disconnect).
    pub fn cleanup_stream(&self, stream_id: &str) {
        let slot = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(stream_id)
        };
        if let Some(slot) = slot {
            slot.cancel.cancel();
        }
    }

    /// Register a per-request `oneshot` reply slot for `/v1/chat` and non-streaming `/v1/chat/completions`.
    pub fn register_reply(
        &self,
        request_id: String,
    ) -> oneshot::Receiver<Result<DirectReply, String>> {
        let (tx, rx) = oneshot::channel();
        let mut map = self
            .pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(request_id, tx);
        rx
    }

    /// Complete a pending synchronous HTTP request. Returns `true` if a waiting HTTP caller existed.
    pub fn resolve_reply(&self, request_id: &str, reply: Result<DirectReply, String>) -> bool {
        let tx = {
            let mut map = self
                .pending_replies
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(request_id)
        };
        if let Some(tx) = tx {
            let _ = tx.send(reply);
            true
        } else {
            false
        }
    }

    /// Remove a timed-out or dropped synchronous HTTP request slot.
    pub fn cancel_reply(&self, request_id: &str) {
        let mut map = self
            .pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(request_id);
    }
}
