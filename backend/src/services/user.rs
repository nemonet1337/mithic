use crate::auth::{hash_password, verify_password};
use crate::db::{Db, queries};
use crate::models::actor::Actor;
use crate::{AppError, Result};
use shared::SignupRequest;

/// ActivityPub 連合用の RSA-2048 鍵ペアを生成する (PEM)
fn generate_keypair() -> Result<(String, String)> {
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
    use rsa::{RsaPrivateKey, RsaPublicKey};

    let mut rng = rand::rngs::OsRng;
    let private_key = RsaPrivateKey::new(&mut rng, 2048)
        .map_err(|e| AppError::Internal(format!("Failed to generate RSA key: {e}")))?;
    let public_key = RsaPublicKey::from(&private_key);

    let private_pem = private_key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| AppError::Internal(format!("Failed to encode private key: {e}")))?
        .to_string();
    let public_pem = public_key
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| AppError::Internal(format!("Failed to encode public key: {e}")))?;

    Ok((private_pem, public_pem))
}

pub async fn register_user(db: &Db, request: SignupRequest, instance_url: &str) -> Result<Actor> {
    if queries::get_actor_by_username(db, &request.username)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some()
    {
        return Err(AppError::Validation(
            "Username is already taken".to_string(),
        ));
    }

    // 鍵生成は CPU バウンドなのでブロッキングプールで実行
    let (password_hash, (private_pem, public_pem)) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            Ok((hash_password(&request.password)?, generate_keypair()?))
        })
        .await
        .map_err(|e| AppError::Internal(format!("Key generation task failed: {e}")))??;

    let mut actor = Actor::new_local(request.username, request.name);
    actor.password_hash = Some(password_hash);
    actor.email = request.email.map(|e| e.to_lowercase());
    actor.private_key = Some(private_pem);
    actor.public_key = Some(public_pem);

    let actor_uri = actor.actor_uri(instance_url);
    actor.uri = Some(actor_uri.clone());
    actor.inbox = Some(actor.inbox_url(instance_url));
    actor.shared_inbox = Some(format!("{instance_url}/inbox"));

    let created = queries::create_actor(db, &actor)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(created)
}

pub async fn authenticate_user(db: &Db, username: &str, password: &str) -> Result<Actor> {
    let actor = queries::get_actor_by_username_or_email(db, username)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::Unauthorized("Invalid username or password".to_string()))?;

    let hash = actor
        .password_hash
        .as_ref()
        .ok_or_else(|| AppError::Unauthorized("Invalid username or password".to_string()))?;

    let password = password.to_owned();
    let hash = hash.clone();
    let valid = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))??;
    if !valid {
        return Err(AppError::Unauthorized(
            "Invalid username or password".to_string(),
        ));
    }

    if actor.is_suspended {
        return Err(AppError::Forbidden("Account is suspended".to_string()));
    }

    Ok(actor)
}
