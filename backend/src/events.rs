//! A broadcast carries routing metadata separately from the public wire format.
use shared::{Note, NoteVisibility, StreamEvent};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

use crate::db::queries::visibility::DeletedAudience;
use crate::models::ActorId;

#[derive(Debug)]
pub struct StreamBroadcast {
    recipient: Option<ActorId>,
    event: StreamEvent,
    pub(crate) deleted_audience: Option<DeletedAudience>,
    payload: OnceLock<axum::extract::ws::Utf8Bytes>,
}

impl StreamBroadcast {
    pub fn note(note: Note) -> Option<Self> {
        matches!(
            note.visibility,
            NoteVisibility::Public | NoteVisibility::Home
        )
        .then(|| Self::new(None, StreamEvent::Note(Box::new(note))))
    }

    pub fn notification(recipient: ActorId, notification: shared::Notification) -> Self {
        Self::new(
            Some(recipient),
            StreamEvent::Notification(Box::new(notification)),
        )
    }

    pub fn deleted(note: &crate::models::Note) -> Self {
        let mut event = Self::new(
            None,
            StreamEvent::NoteDeleted {
                id: note.id.to_string(),
            },
        );
        event.deleted_audience = Some(DeletedAudience {
            author: note.actor_id,
            visibility: note.visibility,
            recipients: note
                .visible_user_ids
                .iter()
                .map(ToString::to_string)
                .collect(),
        });
        event
    }

    fn new(recipient: Option<ActorId>, event: StreamEvent) -> Self {
        Self {
            recipient,
            event,
            deleted_audience: None,
            payload: OnceLock::new(),
        }
    }

    pub(crate) fn for_viewer(&self, viewer: ActorId) -> Option<&StreamEvent> {
        self.recipient
            .is_none_or(|target| target == viewer)
            .then_some(&self.event)
    }

    pub(crate) fn payload(&self) -> serde_json::Result<axum::extract::ws::Utf8Bytes> {
        if let Some(bytes) = self.payload.get() {
            return Ok(bytes.clone());
        }
        let bytes = serde_json::to_string(&self.event)?;
        Ok(self.payload.get_or_init(|| bytes.into()).clone())
    }
}

pub type StreamSender = broadcast::Sender<Arc<StreamBroadcast>>;
pub type StreamReceiver = broadcast::Receiver<Arc<StreamBroadcast>>;

pub fn channel() -> StreamSender {
    broadcast::channel(1024).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recipients_share_payload_but_not_access() {
        let viewer = ActorId::generate();
        let bus = channel();
        let (mut a, mut b) = (bus.subscribe(), bus.subscribe());
        let event = StreamEvent::NoteDeleted { id: "test".into() };
        bus.send(Arc::new(StreamBroadcast::new(Some(viewer), event)))
            .unwrap();
        let first = a.recv().await.unwrap();
        let second = b.recv().await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.for_viewer(viewer).is_some());
        assert!(second.for_viewer(ActorId::generate()).is_none());
        assert_eq!(
            first.payload().unwrap().as_str(),
            r#"{"type":"noteDeleted","body":{"id":"test"}}"#
        );
    }
}
