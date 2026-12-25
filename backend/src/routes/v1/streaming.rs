//! `/api/v1/streaming` WebSocket
//!
//! ワイヤフォーマットは `shared::StreamEvent`:
//! `{ "type": "note"|"notification"|"noteDeleted", "body": ... }`

use axum::{
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use serde::Deserialize;
use shared::StreamEvent;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tracing::{debug, warn};

use crate::AppError;
use crate::models::actor::ActorId;

use crate::db::queries::visibility::stream_access;
use crate::middleware::resolve_bearer;
use crate::state::AppState;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub struct StreamQuery {
    token: Option<String>,
    #[serde(default)]
    resync: bool,
}

pub async fn streaming_handler(
    State(state): State<AppState>,
    Query(query): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, AppError> {
    let token = query
        .token
        .ok_or_else(|| AppError::Unauthorized("Missing token".to_string()))?;
    let auth = resolve_bearer(&state, &token).await?;
    let user_id = auth.user_id;

    Ok(ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, state, user_id, token, query.resync)))
}

async fn handle_socket(
    mut socket: WebSocket,
    state: AppState,
    user_id: ActorId,
    token: String,
    resync: bool,
) {
    let user_id_str = user_id.to_string();
    debug!("Streaming connection opened for {user_id_str}");

    // ponytail: 接続 1000 超では per-user チャネルへ切替を検討
    let mut bus_rx = state.subscribe_stream();

    loop {
        tokio::select! {
            bus_msg = receive_event(&mut bus_rx, resync, &user_id_str) => {
                match bus_msg {
                    Ok(event) => {
                        let Some(frame) = event.for_viewer(user_id) else { continue };
                        if crate::auth::verify_jwt(&token, &state.config().jwt_secret).is_err() {
                            break;
                        }
                        let access = frame_access(&state, &event, frame, &user_id_str, &token).await;
                        match access {
                            Ok(Some(true)) => {}
                            Ok(Some(false)) => continue,
                            Ok(None) => break,
                            Err(e) => {
                                warn!("Stream access check failed: {e}");
                                break;
                            }
                        }
                        let Ok(payload) = event.payload() else {
                            warn!("Failed to encode stream event");
                            continue;
                        };
                        if !send(&mut socket, Message::Text(payload)).await { break; }
                    }
                    Err(RecvError::Lagged(_)) => {
                        send(&mut socket, Message::Close(None)).await;
                        break;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Ping(data))) => {
                        if !send(&mut socket, Message::Pong(data)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {} // client text frames ignored; server is push-only
                    Some(Err(_)) => break,
                }
            }
        }
    }

    debug!("Streaming connection closed for {user_id_str}");
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(10), socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn frame_access(
    state: &AppState,
    event: &crate::events::StreamBroadcast,
    frame: &StreamEvent,
    viewer: &str,
    token: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let (note, sender) = match frame {
        StreamEvent::Note(n) => (Some(n.as_ref()), None),
        StreamEvent::Notification(n) => (n.note.as_ref(), n.sender.as_ref().map(|a| a.id.as_str())),
        StreamEvent::NoteDeleted { .. } => {
            return match &event.deleted_audience {
                Some(audience) => audience.allowed(state.db(), viewer, token).await,
                None => Ok(Some(false)),
            };
        }
    };
    let ids: Vec<_> = std::iter::successors(note, |n| n.renote.as_deref())
        .map(|n| n.id.as_str())
        .collect();
    stream_access(state.db(), viewer, token, &ids, sender).await
}

async fn receive_event<T: Clone>(
    rx: &mut Receiver<T>,
    resync: bool,
    user_id: &str,
) -> Result<T, RecvError> {
    loop {
        let result = rx.recv().await;
        if let Err(RecvError::Lagged(n)) = result {
            warn!("Stream bus lagged by {n} messages for {user_id}");
            // Legacy clients have no recovery protocol. Continue from the oldest retained event.
            if !resync {
                continue;
            }
        }
        return result;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lag_requires_reconnect_only_for_opted_in_clients() {
        let (tx, mut legacy) = tokio::sync::broadcast::channel(1);
        let mut current = tx.subscribe();
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        assert_eq!(
            receive_event(&mut current, true, "test").await,
            Err(RecvError::Lagged(1))
        );
        assert_eq!(receive_event(&mut legacy, false, "test").await, Ok(2));
        drop(tx);
        assert_eq!(
            receive_event(&mut legacy, false, "test").await,
            Err(RecvError::Closed)
        );
    }
}
