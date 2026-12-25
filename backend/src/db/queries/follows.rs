use crate::db::Db;
use crate::db::queries::actors::ActorRow;
use crate::models::actor::{Actor, ActorId};

pub async fn follow_user(
    db: &Db,
    follower: &ActorId,
    followee: &ActorId,
    accepted: bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let changed = sqlx::query(
        "INSERT INTO follows (follower_id,followee_id,is_accepted)
         SELECT $1::text,$2::text,$3::bool WHERE NOT EXISTS (
            SELECT 1 FROM blocks WHERE (blocker_id = $1 AND blocked_id = $2)
                OR (blocker_id = $2 AND blocked_id = $1))
         ON CONFLICT (follower_id,followee_id) DO UPDATE SET is_accepted = true
         WHERE NOT follows.is_accepted AND EXCLUDED.is_accepted",
    )
    .bind(follower.to_string())
    .bind(followee.to_string())
    .bind(accepted)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if accepted && changed {
        update_counts(&mut tx, *follower, *followee, 1).await?;
    }
    tx.commit().await?;
    Ok(changed)
}

pub(crate) async fn accept_request(
    db: &Db,
    follower: ActorId,
    followee: ActorId,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let changed = sqlx::query(
        "UPDATE follows SET is_accepted = true
        WHERE follower_id = $1 AND followee_id = $2 AND NOT is_accepted
        AND NOT EXISTS (SELECT 1 FROM blocks WHERE (blocker_id = $1 AND blocked_id = $2)
          OR (blocker_id = $2 AND blocked_id = $1))",
    )
    .bind(follower.to_string())
    .bind(followee.to_string())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if changed {
        update_counts(&mut tx, follower, followee, 1).await?;
    }
    tx.commit().await?;
    Ok(changed)
}

pub async fn unfollow_user(
    db: &Db,
    follower: &ActorId,
    followee: &ActorId,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let accepted: Option<bool> = sqlx::query_scalar(
        "DELETE FROM follows WHERE follower_id = $1 AND followee_id = $2 RETURNING is_accepted",
    )
    .bind(follower.to_string())
    .bind(followee.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    if accepted == Some(true) {
        update_counts(&mut tx, *follower, *followee, -1).await?;
    }
    tx.commit().await
}

async fn update_counts(
    tx: &mut sqlx::PgConnection,
    follower: ActorId,
    followee: ActorId,
    delta: i32,
) -> Result<(), sqlx::Error> {
    // Reciprocal follows acquire the two user locks in the same order.
    sqlx::query("WITH pair AS (SELECT id FROM users WHERE id IN ($1,$2) ORDER BY id FOR UPDATE)
        UPDATE users u SET
          following_count = GREATEST(0, u.following_count + CASE WHEN u.id = $1 THEN $3::int ELSE 0 END),
          followers_count = GREATEST(0, u.followers_count + CASE WHEN u.id = $2 THEN $3::int ELSE 0 END)
        FROM pair WHERE u.id = pair.id")
        .bind(follower.to_string()).bind(followee.to_string()).bind(delta).execute(tx).await?;
    Ok(())
}

pub async fn block_user(db: &Db, blocker_id: &ActorId, blocked_id: &ActorId) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO blocks (blocker_id, blocked_id, created_at) VALUES ($1, $2, $3)
         ON CONFLICT (blocker_id, blocked_id) DO NOTHING",
    )
    .bind(blocker_id.to_string())
    .bind(blocked_id.to_string())
    .bind(chrono::Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn unblock_user(
    db: &Db,
    blocker_id: &ActorId,
    blocked_id: &ActorId,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM blocks WHERE blocker_id = $1 AND blocked_id = $2")
        .bind(blocker_id.to_string())
        .bind(blocked_id.to_string())
        .execute(db)
        .await?;
    Ok(())
}

pub async fn mute_user(db: &Db, muter_id: &ActorId, muted_id: &ActorId) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO mutes (muter_id, muted_id, created_at) VALUES ($1, $2, $3)
         ON CONFLICT (muter_id, muted_id) DO NOTHING",
    )
    .bind(muter_id.to_string())
    .bind(muted_id.to_string())
    .bind(chrono::Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn unmute_user(db: &Db, muter_id: &ActorId, muted_id: &ActorId) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mutes WHERE muter_id = $1 AND muted_id = $2")
        .bind(muter_id.to_string())
        .bind(muted_id.to_string())
        .execute(db)
        .await?;
    Ok(())
}

pub async fn is_following(
    db: &Db,
    follower_id: &ActorId,
    followee_id: &ActorId,
) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM follows
            WHERE follower_id = $1 AND followee_id = $2 AND is_accepted
        )",
    )
    .bind(follower_id.to_string())
    .bind(followee_id.to_string())
    .fetch_one(db)
    .await?;
    Ok(exists)
}

/// フォローリクエストの状態。`None` = フォロー関係なし、`Some(false)` = 承認待ち
pub async fn follow_request_state(
    db: &Db,
    follower_id: &ActorId,
    followee_id: &ActorId,
) -> anyhow::Result<Option<bool>> {
    let state: Option<bool> = sqlx::query_scalar(
        "SELECT is_accepted FROM follows
         WHERE follower_id = $1 AND followee_id = $2 LIMIT 1",
    )
    .bind(follower_id.to_string())
    .bind(followee_id.to_string())
    .fetch_optional(db)
    .await?;
    Ok(state)
}

pub async fn is_blocking(
    db: &Db,
    blocker_id: &ActorId,
    blocked_id: &ActorId,
) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM blocks WHERE blocker_id = $1 AND blocked_id = $2)",
    )
    .bind(blocker_id.to_string())
    .bind(blocked_id.to_string())
    .fetch_one(db)
    .await?;
    Ok(exists)
}

pub async fn is_muting(db: &Db, muter_id: &ActorId, muted_id: &ActorId) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mutes WHERE muter_id = $1 AND muted_id = $2)",
    )
    .bind(muter_id.to_string())
    .bind(muted_id.to_string())
    .fetch_one(db)
    .await?;
    Ok(exists)
}

pub async fn get_following(db: &Db, user_id: &ActorId) -> anyhow::Result<Vec<Actor>> {
    let rows = sqlx::query_as::<_, ActorRow>(
        "SELECT u.*
         FROM users u
         JOIN follows f ON u.id = f.followee_id
         WHERE f.follower_id = $1 AND f.is_accepted",
    )
    .bind(user_id.to_string())
    .fetch_all(db)
    .await?;

    rows.into_iter().map(Actor::try_from).collect()
}

pub async fn get_followers(db: &Db, user_id: &ActorId) -> anyhow::Result<Vec<Actor>> {
    let rows = sqlx::query_as::<_, ActorRow>(
        "SELECT u.*
         FROM users u
         JOIN follows f ON u.id = f.follower_id
         WHERE f.followee_id = $1 AND f.is_accepted",
    )
    .bind(user_id.to_string())
    .fetch_all(db)
    .await?;

    rows.into_iter().map(Actor::try_from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::{create_actor, get_actor_by_id};
    #[sqlx::test]
    #[ignore = "requires PostgreSQL with CREATE DATABASE"]
    async fn replayed_transitions_change_counts_once(db: Db) -> anyhow::Result<()> {
        let a = create_actor(&db, &Actor::new_local("a".into(), None))
            .await?
            .id;
        let b = create_actor(&db, &Actor::new_local("b".into(), None))
            .await?
            .id;
        assert!(!accept_request(&db, a, b).await?);
        assert!(follow_user(&db, &a, &b, false).await?);
        let (one, two) = tokio::join!(accept_request(&db, a, b), accept_request(&db, a, b));
        assert_ne!(one?, two?);
        assert!(!follow_user(&db, &a, &b, true).await?);
        assert_eq!(get_actor_by_id(&db, &b).await?.unwrap().followers_count, 1);
        tokio::try_join!(unfollow_user(&db, &a, &b), unfollow_user(&db, &a, &b))?;
        assert_eq!(get_actor_by_id(&db, &a).await?.unwrap().following_count, 0);
        Ok(())
    }
}
