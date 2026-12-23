use adaclaw_core::channel::{InboundMessage, MessageBus, OutboundMessage};
use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

const BACKPRESSURE_TIMEOUT_MS: u64 = 500;

#[derive(Clone)]
pub struct AppMessageBus {
    inbound_tx: mpsc::Sender<InboundMessage>,
    outbound_tx: broadcast::Sender<OutboundMessage>,
    allowlist: Vec<String>,
}

impl AppMessageBus {
    pub fn new(
        inbound_tx: mpsc::Sender<InboundMessage>,
        outbound_tx: broadcast::Sender<OutboundMessage>,
        allowlist: Vec<String>,
    ) -> Self {
        Self {
            inbound_tx,
            outbound_tx,
            allowlist,
        }
    }

    pub fn subscribe_outbound(&self) -> broadcast::Receiver<OutboundMessage> {
        self.outbound_tx.subscribe()
    }

    pub fn send_outbound(&self, msg: OutboundMessage) -> Result<()> {
        let _ = self.outbound_tx.send(msg);
        Ok(())
    }

    /// Bypass sender allowlist for trusted internal system events (sub-agent
    /// replies, heartbeat tasks). Returns `Err` if queue is full or closed.
    pub async fn send_inbound_bypass(&self, msg: InboundMessage) -> Result<()> {
        match tokio::time::timeout(
            std::time::Duration::from_millis(BACKPRESSURE_TIMEOUT_MS),
            self.inbound_tx.send(msg),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow::anyhow!("bus bypass error: {}", e)),
            Err(_) => {
                warn!(
                    "MessageBus bypass: inbound queue full after {}ms",
                    BACKPRESSURE_TIMEOUT_MS
                );
                Err(anyhow::anyhow!(
                    "MessageBus backpressure timeout ({}ms): inbound queue is full",
                    BACKPRESSURE_TIMEOUT_MS
                ))
            }
        }
    }
}

#[async_trait]
impl MessageBus for AppMessageBus {
    async fn send_inbound(&self, msg: InboundMessage) -> Result<()> {
        if !self.allowlist.is_empty()
            && !self.allowlist.contains(&msg.sender_id)
            && !self.allowlist.contains(&msg.sender_name)
        {
            return Err(anyhow::anyhow!(
                "Unauthorized sender (deny-by-default): {}",
                msg.sender_id
            ));
        }

        match tokio::time::timeout(
            std::time::Duration::from_millis(BACKPRESSURE_TIMEOUT_MS),
            self.inbound_tx.send(msg),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow::anyhow!("MessageBus closed: {}", e)),
            Err(_timeout) => {
                warn!(
                    "MessageBus inbound channel full after {}ms — rejecting with backpressure error",
                    BACKPRESSURE_TIMEOUT_MS
                );
                Err(anyhow::anyhow!(
                    "Server busy: inbound message queue full (timed out after {}ms)",
                    BACKPRESSURE_TIMEOUT_MS
                ))
            }
        }
    }
}
