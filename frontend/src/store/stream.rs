use std::collections::HashSet;

use leptos::prelude::*;

use crate::store::NotificationStore;
use shared::Note;
#[cfg(target_arch = "wasm32")]
use shared::NoteVisibility;
#[cfg(target_arch = "wasm32")]
use shared::StreamEvent;

#[derive(Clone, Copy)]
pub struct StreamStore {
    pub refresh: RwSignal<()>,
    pub latest_note: RwSignal<Option<Note>>,
    pub deleted_ids: RwSignal<HashSet<String>>,
}

impl StreamStore {
    pub fn new() -> Self {
        Self {
            refresh: RwSignal::new(()),
            latest_note: RwSignal::new(None),
            deleted_ids: RwSignal::new(HashSet::new()),
        }
    }

    pub fn mark_deleted(&self, id: impl Into<String>) {
        let id = id.into();
        self.deleted_ids.update(|set| {
            set.insert(id);
        });
    }

    pub fn visible(&self, notes: Vec<Note>) -> Vec<Note> {
        self.deleted_ids.with(|deleted| {
            notes
                .into_iter()
                .filter(|n| !note_is_deleted(n, deleted))
                .collect()
        })
    }
}

fn note_is_deleted(note: &Note, deleted: &HashSet<String>) -> bool {
    deleted.contains(&note.id)
        || note
            .renote
            .as_ref()
            .is_some_and(|inner| deleted.contains(&inner.id))
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
struct SeenNoteBuffer {
    seen: HashSet<String>,
    order: std::collections::VecDeque<String>,
    capacity: usize,
}

#[cfg(target_arch = "wasm32")]
impl SeenNoteBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: std::collections::VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn insert(&mut self, id: String) -> bool {
        if self.seen.contains(&id) {
            return false;
        }
        if self.order.len() >= self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        self.order.push_back(id.clone());
        self.seen.insert(id);
        true
    }
}

#[cfg(target_arch = "wasm32")]
pub fn connect_stream(token: String, stream: StreamStore, notif_store: NotificationStore) {
    use futures_util::StreamExt;
    use gloo_net::websocket::{Message, State, futures::WebSocket};
    use gloo_timers::future::TimeoutFuture;

    let Some(window) = web_sys::window() else {
        return;
    };
    let location = window.location();
    let host = location.host().unwrap_or_else(|_| "localhost:3000".into());
    let protocol = match location.protocol().ok().as_deref() {
        Some("https:") => "wss",
        _ => "ws",
    };
    let url = format!("{protocol}://{host}/api/v1/streaming?resync=true&token={token}");

    // The owning Effect cancels both the socket and pending retry on logout.
    leptos::task::spawn_local_scoped_with_cancellation(async move {
        let mut seen = SeenNoteBuffer::new(200);
        let mut reconnecting = false;
        loop {
            if let Ok(mut ws) = WebSocket::open(&url) {
                // WebSocket::open returns before the upgrade completes.
                while matches!(ws.state(), State::Connecting) {
                    TimeoutFuture::new(50).await;
                }
                if matches!(ws.state(), State::Open) && reconnecting {
                    stream.latest_note.set(None);
                    stream.refresh.set(());
                }
                while let Some(message) = ws.next().await {
                    let Ok(message) = message else { break };
                    let Message::Text(text) = message else {
                        continue;
                    };
                    match serde_json::from_str::<StreamEvent>(&text) {
                        Ok(StreamEvent::Note(note))
                            if note.visibility != NoteVisibility::Specified
                                && seen.insert(note.id.clone()) =>
                        {
                            stream.latest_note.set(Some(*note))
                        }
                        Ok(StreamEvent::Notification(n))
                            if !n
                                .note
                                .as_ref()
                                .is_some_and(|n| n.visibility == NoteVisibility::Specified) =>
                        {
                            notif_store
                                .unread_notifications
                                .update(|count| *count = count.saturating_add(1));
                        }
                        Ok(StreamEvent::NoteDeleted { id }) => stream.mark_deleted(id),
                        _ => {}
                    }
                }
            }
            reconnecting = true;
            TimeoutFuture::new(3_000).await;
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
pub fn connect_stream(_token: String, _stream: StreamStore, _notif_store: NotificationStore) {}
