//! v1 共通ヘルパー

use crate::db::queries::NoteWithAuthor;
use crate::models::actor::ActorId;
use crate::models::note::NoteId;
use crate::{AppError, Result};
use serde::Deserialize;
use serde_json::Value;
use shared::Note as NoteDto;

use crate::dto::notes_to_dtos;
use crate::state::AppState;

/// フロントの `request::<(), _>` は JSON `null` を期待する
pub fn ok_null() -> axum::Json<Value> {
    axum::Json(Value::Null)
}

#[derive(Debug, Deserialize)]
pub struct PagingQuery {
    pub limit: Option<usize>,
    pub since_id: Option<String>,
    pub until_id: Option<String>,
}

pub(crate) use crate::models::note::parse_note_id;
pub fn parse_optional_note_id(raw: &Option<String>) -> Result<Option<NoteId>> {
    raw.as_deref().map(parse_note_id).transpose()
}

pub fn parse_actor_id(raw: &str) -> Result<ActorId> {
    raw.parse::<ActorId>()
        .map_err(|_| AppError::Validation("Invalid user id".to_string()))
}

pub async fn rows_to_dtos(state: &AppState, rows: Vec<NoteWithAuthor>) -> Vec<NoteDto> {
    rows_to_dtos_for(state, rows, None).await
}

pub async fn rows_to_dtos_for(
    state: &AppState,
    rows: Vec<NoteWithAuthor>,
    viewer_id: Option<&str>,
) -> Vec<NoteDto> {
    notes_to_dtos(state, &rows, viewer_id).await
}

pub fn normalize_handle(handle: &str) -> String {
    handle.trim().trim_start_matches('@').to_string()
}
