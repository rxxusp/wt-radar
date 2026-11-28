//! NATS-backed [`PubSubBus`] for sub-millisecond Fleet Mode event fan-out
//! on subjects `wt_radar.repo.<repo_hash>`.

use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use futures::StreamExt;
use tokio::sync::broadcast;
use wt_radar_proto::{BusError, BusMessage, PubSubBus};

/// Format a NATS subject `wt_radar.repo.<repo_hash>` with safe subject token characters.
pub fn nats_subject_for_repo(repo_hash: &str) -> String {
    let sanitized: String = repo_hash
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("wt_radar.repo.{sanitized}")
}

/// NATS-backed [`PubSubBus`] implementation using `async-nats`.
pub struct NatsPubSub {
    client: async_nats::Client,
    capacity: usize,
    topics: Arc<DashMap<String, broadcast::Sender<BusMessage>>>,
}

impl NatsPubSub {
    /// Connect to a NATS server or cluster URL (e.g. `nats://127.0.0.1:4222`).
    pub async fn connect(nats_url: &str, capacity: usize) -> Result<Self, BusError> {
        let client = async_nats::connect(nats_url)
            .await
            .map_err(|e| BusError::Transport(format!("NATS connect failed: {e}")))?;
        Ok(Self {
            client,
            capacity: capacity.max(16),
            topics: Arc::new(DashMap::new()),
        })
    }
}

#[async_trait]
impl PubSubBus for NatsPubSub {
    async fn publish(&self, topic: &str, message: BusMessage) -> Result<usize, BusError> {
        let subject = nats_subject_for_repo(topic);
        let payload = serde_json::to_vec(&message)
            .map_err(|e| BusError::Transport(format!("serialize BusMessage: {e}")))?;

        self.client
            .publish(subject, payload.into())
            .await
            .map_err(|e| BusError::Transport(format!("NATS publish failed: {e}")))?;

        let local_receivers = self
            .topics
            .get(topic)
            .map(|tx| tx.receiver_count())
            .unwrap_or(0);
        Ok(local_receivers)
    }

    async fn subscribe(&self, topic: &str) -> Result<broadcast::Receiver<BusMessage>, BusError> {
        if let Some(tx) = self.topics.get(topic) {
            return Ok(tx.subscribe());
        }

        let subject = nats_subject_for_repo(topic);
        let mut subscriber = self
            .client
            .subscribe(subject)
            .await
            .map_err(|e| BusError::Transport(format!("NATS subscribe failed: {e}")))?;

        let (tx, rx) = broadcast::channel(self.capacity);
        self.topics.insert(topic.to_string(), tx.clone());

        let topics_ref = Arc::clone(&self.topics);
        let topic_name = topic.to_string();

        tokio::spawn(async move {
            while let Some(msg) = subscriber.next().await {
                if tx.receiver_count() == 0 {
                    topics_ref.remove(&topic_name);
                    break;
                }
                match serde_json::from_slice::<BusMessage>(&msg.payload) {
                    Ok(bus_msg) => {
                        let _ = tx.send(bus_msg);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to decode NATS BusMessage");
                    }
                }
            }
            topics_ref.remove(&topic_name);
        });

        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nats_subject_uses_expected_prefix_and_sanitizes_tokens() {
        assert_eq!(
            nats_subject_for_repo("abcdef0123456789"),
            "wt_radar.repo.abcdef0123456789"
        );
        assert_eq!(
            nats_subject_for_repo("repo.with spaces*and>wildcards"),
            "wt_radar.repo.repo_with_spaces_and_wildcards"
        );
    }
}
