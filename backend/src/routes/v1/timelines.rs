//! Timelines: home / local / global / hashtag + trending hashtags

use crate::db::cache;
use crate::db::queries::{
    get_global_timeline, get_home_timeline, get_local_timeline, get_notes_by_tag, get_trending_tags,
};
use crate::{AppError, AuthUser, Result};
use axum::{
    Extension,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::Response,
};
use serde::Deserialize;
use shared::{Hashtag, Note as NoteDto};

use crate::http_cache::{CC_TIMELINE, CC_TRENDING, json_with_cache};
use crate::routes::v1::common::{
    PagingQuery, parse_optional_note_id, rows_to_dtos, rows_to_dtos_for,
};
use crate::state::AppState;

/// home は認証必須 (個人タイムラインのため JSON キャッシュしない)
pub async fn timeline_home(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthUser>,
    Query(paging): Query<PagingQuery>,
) -> Result<axum::Json<Vec<NoteDto>>> {
    let limit = paging.limit.unwrap_or(20).min(100);
    let since_id = parse_optional_note_id(&paging.since_id)?;
    let until_id = parse_optional_note_id(&paging.until_id)?;

    let rows = get_home_timeline(state.db(), &auth.user_id, limit, since_id, until_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(axum::Json(
        rows_to_dtos_for(&state, rows, Some(&auth.user_id.to_string())).await,
    ))
}

pub async fn timeline_local(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: Option<Extension<AuthUser>>,
    Query(paging): Query<PagingQuery>,
) -> Result<Response> {
    public_timeline(&state, "local", headers, auth, paging).await
}

pub async fn timeline_global(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: Option<Extension<AuthUser>>,
    Query(paging): Query<PagingQuery>,
) -> Result<Response> {
    public_timeline(&state, "global", headers, auth, paging).await
}

async fn public_timeline(
    state: &AppState,
    kind: &str,
    headers: HeaderMap,
    auth: Option<Extension<AuthUser>>,
    paging: PagingQuery,
) -> Result<Response> {
    let limit = paging.limit.unwrap_or(20).min(100);
    let since_id = parse_optional_note_id(&paging.since_id)?;
    let until_id = parse_optional_note_id(&paging.until_id)?;
    let mut dtos = load_public_timeline(state, kind, limit, since_id, until_id).await?;
    let viewer = auth.map(|a| a.user_id);
    crate::db::queries::visibility::filter_feed(state.db(), viewer, &mut dtos).await?;
    if viewer.is_none() && since_id.is_none() && until_id.is_none() {
        Ok(json_with_cache(&headers, dtos, CC_TIMELINE))
    } else {
        Ok(axum::Json(dtos).into_response())
    }
}

async fn load_public_timeline(
    state: &AppState,
    kind: &str,
    limit: usize,
    since_id: Option<crate::models::note::NoteId>,
    until_id: Option<crate::models::note::NoteId>,
) -> Result<Vec<NoteDto>> {
    // 先頭ページのみ Redis JSON キャッシュ
    if since_id.is_none() && until_id.is_none() {
        let key = cache::timeline_json_key(kind, limit);
        if let Some(dtos) = cache::get_json::<Vec<NoteDto>>(state.redis(), &key).await {
            return Ok(dtos);
        }
    }

    let rows = match kind {
        "local" => get_local_timeline(state.db(), limit, since_id, until_id).await,
        "global" => get_global_timeline(state.db(), limit, since_id, until_id).await,
        _ => return Err(AppError::Validation(format!("Unknown timeline: {kind}"))),
    }
    .map_err(|e| AppError::Internal(e.to_string()))?;

    let dtos = rows_to_dtos(state, rows).await;
    if since_id.is_none() && until_id.is_none() {
        let key = cache::timeline_json_key(kind, limit);
        let _ = cache::set_json(state.redis(), &key, &dtos, cache::TIMELINE_JSON_TTL_SECS).await;
    }
    Ok(dtos)
}

pub async fn timeline_hashtag(
    State(state): State<AppState>,
    auth: Option<Extension<AuthUser>>,
    Path(tag): Path<String>,
    Query(paging): Query<PagingQuery>,
) -> Result<axum::Json<Vec<NoteDto>>> {
    let limit = paging.limit.unwrap_or(20).min(100);
    let tag = tag.trim_start_matches('#').to_string();
    let rows = get_notes_by_tag(state.db(), &tag, auth.map(|a| a.user_id), limit)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(axum::Json(rows_to_dtos(&state, rows).await))
}

#[derive(Debug, Deserialize)]
pub struct TrendingQuery {
    pub limit: Option<usize>,
}

pub async fn trending_hashtags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TrendingQuery>,
) -> Result<Response> {
    let limit = query.limit.unwrap_or(10).min(50);
    let key = cache::trending_json_key(limit);

    if let Some(hashtags) = cache::get_json::<Vec<Hashtag>>(state.redis(), &key).await {
        return Ok(json_with_cache(&headers, hashtags, CC_TRENDING));
    }

    let tags = get_trending_tags(state.db(), limit)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let hashtags: Vec<Hashtag> = tags
        .into_iter()
        .map(|(tag, count)| Hashtag {
            tag: if tag.starts_with('#') {
                tag
            } else {
                format!("#{tag}")
            },
            count,
        })
        .collect();

    let _ = cache::set_json(
        state.redis(),
        &key,
        &hashtags,
        cache::TRENDING_JSON_TTL_SECS,
    )
    .await;

    Ok(json_with_cache(&headers, hashtags, CC_TRENDING))
}

use axum::response::IntoResponse;
