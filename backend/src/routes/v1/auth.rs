//! Auth: register / login / refresh / logout

use axum::{Extension, Json, extract::State};
use chrono::Utc;
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shared::{LoginRequest, RefreshRequest, SignupRequest, TokenPair};

use crate::auth::generate_jwt;
use crate::db::queries::{get_actor_by_id, update_actor_token};
use crate::models::actor::ActorId;
use crate::{AppError, AuthUser, Result};

use crate::dto::actor_to_user;
use crate::routes::v1::common::{normalize_handle, ok_null};
use crate::services::user::{authenticate_user, register_user};
use crate::state::AppState;

const REFRESH_EXPIRY_HOURS: i64 = 24 * 30;

#[derive(Serialize, Deserialize)]
struct RefreshClaims {
    sub: String,
    exp: usize,
    typ: String,
    #[serde(default)]
    session: Option<String>,
}

fn session_hash(token: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

fn generate_refresh_token(user_id: &str, secret: &str, access: &str) -> Result<String> {
    let exp = (Utc::now().timestamp() + REFRESH_EXPIRY_HOURS * 3600) as usize;
    let claims = RefreshClaims {
        sub: user_id.to_string(),
        exp,
        typ: "refresh".to_string(),
        session: Some(session_hash(access)),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| AppError::Internal(format!("Failed to generate refresh token: {e}")))
}

async fn token_pair(
    state: &AppState,
    actor: &crate::models::actor::Actor,
    previous: Option<&str>,
) -> Result<TokenPair> {
    if actor.is_suspended {
        return Err(AppError::Forbidden("Account is suspended".into()));
    }
    let access = generate_jwt(
        &actor.id.to_string(),
        &state.config().jwt_secret,
        state.config().jwt_expiry_hours,
    )?;
    let refresh =
        generate_refresh_token(&actor.id.to_string(), &state.config().jwt_secret, &access)?;
    let updated = sqlx::query(
        "UPDATE users SET token = $2 WHERE id = $1 AND NOT is_suspended
        AND ($3::text IS NULL OR token = $3)",
    )
    .bind(actor.id.to_string())
    .bind(&access)
    .bind(previous)
    .execute(state.db())
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Unauthorized("Session expired".into()));
    }
    Ok(TokenPair {
        access_token: access,
        refresh_token: refresh,
        user: actor_to_user(actor),
    })
}

pub async fn login(
    State(state): State<AppState>,
    Json(request): Json<LoginRequest>,
) -> Result<Json<TokenPair>> {
    let actor = authenticate_user(
        state.db(),
        &normalize_handle(&request.handle),
        &request.password,
    )
    .await?;
    Ok(Json(token_pair(&state, &actor, None).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterRequest {
    handle: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    password: String,
}

pub async fn register(
    State(state): State<AppState>,
    Json(request): Json<RegisterRequest>,
) -> Result<Json<TokenPair>> {
    let username = normalize_handle(&request.handle);
    if username.len() < 3
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(AppError::Validation("Invalid handle".to_string()));
    }
    if request.password.len() < 8 {
        return Err(AppError::Validation(
            "Password must be at least 8 characters".to_string(),
        ));
    }

    let signup = SignupRequest {
        username,
        password: request.password,
        name: request.display_name,
        email: request.email,
    };
    let actor = register_user(state.db(), signup, &state.config().instance_url).await?;
    Ok(Json(token_pair(&state, &actor, None).await?))
}

pub async fn refresh(
    State(state): State<AppState>,
    Json(request): Json<RefreshRequest>,
) -> Result<Json<TokenPair>> {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};

    let data = decode::<RefreshClaims>(
        &request.refresh_token,
        &DecodingKey::from_secret(state.config().jwt_secret.as_bytes()),
        &Validation::new(Algorithm::HS256),
    )
    .map_err(|_| AppError::Unauthorized("Invalid refresh token".to_string()))?;

    if data.claims.typ != "refresh" {
        return Err(AppError::Unauthorized("Invalid token type".to_string()));
    }

    let user_id = data
        .claims
        .sub
        .parse::<ActorId>()
        .map_err(|_| AppError::Unauthorized("Invalid user ID".to_string()))?;

    let actor = get_actor_by_id(state.db(), &user_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::Unauthorized("User not found".to_string()))?;

    let current = actor
        .token
        .as_deref()
        .ok_or_else(|| AppError::Unauthorized("Session expired".into()))?;
    // Pre-upgrade pairs have no session hash or jti. Only permit that combination.
    let matches = match data.claims.session {
        Some(hash) => hash == session_hash(current),
        None => {
            let mut validation = Validation::new(Algorithm::HS256);
            validation.validate_exp = false; // stored access token may have expired
            decode::<crate::auth::Claims>(
                current,
                &DecodingKey::from_secret(state.config().jwt_secret.as_bytes()),
                &validation,
            )
            .is_ok_and(|data| {
                data.claims.jti.is_none()
                    && data.claims.typ == "access"
                    && data.claims.sub == actor.id.to_string()
            })
        }
    };
    if !matches {
        return Err(AppError::Unauthorized("Session expired".into()));
    }
    Ok(Json(token_pair(&state, &actor, Some(current)).await?))
}

pub async fn logout(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthUser>,
) -> Result<Json<Value>> {
    update_actor_token(state.db(), &auth.user_id, None)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(ok_null())
}
