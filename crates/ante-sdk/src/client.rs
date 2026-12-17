// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The client end of one connection: an op sender and an event receiver.

use ante_protocol_shape::{ContextMessage, EventMsg, Evt, Id, Op, OpMsg, SessionContext, op_msg};
use thiserror::Error;
use tokio::sync::mpsc::{Sender, UnboundedReceiver, error::TrySendError};

/// The connection is gone: the host end no longer receives ops.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("connection closed")]
pub struct Closed;

/// Sends ops to the host. Clone freely; every clone feeds the same connection.
#[derive(Clone)]
pub struct OpSender {
    inner: Sender<OpMsg>,
}

impl OpSender {
    pub fn new(inner: Sender<OpMsg>) -> Self {
        Self { inner }
    }

    /// Non-blocking send for callers that cannot await (UI event handlers).
    /// A full channel is a backpressure bug and is logged at error level; a
    /// closed one is expected during shutdown and logged at debug.
    pub fn try_send(&self, msg: OpMsg) {
        match self.inner.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => tracing::error!("op channel full, dropping message"),
            Err(TrySendError::Closed(_)) => {
                tracing::debug!("op channel closed, dropping message")
            }
        }
    }

    pub async fn send(&self, msg: OpMsg) -> Result<(), Closed> {
        self.inner.send(msg).await.map_err(|_| Closed)
    }
}

/// Events from the host. The channel is unbounded: the host neither waits
/// on nor drops for a slow client, so a client that stops reading builds a
/// backlog rather than losing events.
pub type EventReceiver = UnboundedReceiver<EventMsg>;

/// One connection to an Ante host, seen from the client. Which session it
/// drives is decided by the ops sent over it (`StartSession`,
/// `ResumeSession`), never by how it was opened.
pub struct Client {
    sender: OpSender,
    receiver: EventReceiver,
}

impl Client {
    /// Assemble a client from its two halves — the inverse of
    /// [`Self::into_parts`]. Hosts and connectors build clients this way.
    pub fn from_parts(sender: OpSender, receiver: EventReceiver) -> Self {
        Self { sender, receiver }
    }

    /// Split into the op sender and the event receiver, for callers that
    /// drive the two sides from different places.
    pub fn into_parts(self) -> (OpSender, EventReceiver) {
        (self.sender, self.receiver)
    }

    pub fn sender(&self) -> OpSender {
        self.sender.clone()
    }

    /// Send `op` and hand back the id it was stamped with: the `parent` of
    /// every event that answers it.
    pub async fn send(&self, op: Op) -> Result<Id, Closed> {
        let msg = op_msg(op);
        let id = msg.id;
        self.sender.send(msg).await?;
        Ok(id)
    }

    /// Ask the host for the editable conversation and its revision.
    /// The matching response is [`Evt::ContextSnapshot`].
    pub async fn request_context(&self) -> Result<Id, Closed> {
        self.send(Op::GetContext).await
    }

    /// Replace the editable conversation from a prior snapshot. The host
    /// refuses the update if its revision changed or the session is busy.
    /// The matching response is [`Evt::ContextReplaced`], or an error event.
    pub async fn replace_context(&self, context: SessionContext) -> Result<Id, Closed> {
        self.send(Op::ReplaceContext {
            expected_revision: context.revision,
            messages: context.messages,
        })
        .await
    }

    /// Replace conversation messages with an explicit revision check.
    pub async fn replace_context_messages(
        &self,
        expected_revision: u64,
        messages: Vec<ContextMessage>,
    ) -> Result<Id, Closed> {
        self.send(Op::ReplaceContext { expected_revision, messages }).await
    }

    /// The next event, or `None` once the connection has ended.
    pub async fn next_event(&mut self) -> Option<EventMsg> {
        self.receiver.recv().await
    }

    /// End this connection's session and wait for the host to confirm.
    /// Sends `Shutdown`, then drains events until `Goodbye` or the end of
    /// the stream. `Goodbye` confirms connection closure, even if session
    /// teardown failed; this method discards preceding events, including
    /// errors. A failed send is not an error here: a closed channel means
    /// the connection already ended.
    pub async fn close(mut self) {
        let _ = self.send(Op::Shutdown).await;
        while let Some(msg) = self.receiver.recv().await {
            if matches!(msg.event, Evt::Goodbye) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_protocol_shape::event_msg;

    #[tokio::test]
    async fn context_helpers_send_snapshot_and_replacement_ops() {
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel(4);
        let (_evt_tx, evt_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client::from_parts(OpSender::new(op_tx), evt_rx);

        let request_id = client.request_context().await.expect("send context request");
        let request = op_rx.recv().await.expect("queued request");
        assert_eq!(request.id, request_id);
        assert!(matches!(request.op, Op::GetContext));

        let context = SessionContext {
            revision: 12,
            messages: vec![ContextMessage::new("user", "keep the API change")],
        };
        let replace_id = client.replace_context(context).await.expect("send replacement");
        let replace = op_rx.recv().await.expect("queued replacement");
        assert_eq!(replace.id, replace_id);
        assert!(matches!(
            replace.op,
            Op::ReplaceContext { expected_revision: 12, messages }
                if messages.len() == 1 && messages[0].0["content"] == "keep the API change"
        ));
    }

    #[tokio::test]
    async fn close_stops_at_goodbye_and_tolerates_a_gone_host() {
        let (op_tx, op_rx) = tokio::sync::mpsc::channel(1);
        let (evt_tx, evt_rx) = tokio::sync::mpsc::unbounded_channel();
        // The host end is already gone: sending Shutdown fails, and the
        // pre-queued events end with Goodbye ahead of a trailing event that
        // must not be waited for.
        drop(op_rx);
        for event in [Evt::Info("bye".into()), Evt::Goodbye, Evt::Info("late".into())] {
            evt_tx.send(event_msg(event, None)).expect("queue event");
        }

        let client = Client::from_parts(OpSender::new(op_tx), evt_rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), client.close())
            .await
            .expect("close must return once Goodbye is seen");
    }
}
