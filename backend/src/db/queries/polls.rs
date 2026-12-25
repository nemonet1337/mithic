use crate::db::Db;

pub async fn vote_poll(
    db: &Db,
    poll_id: &str,
    actor_id: &str,
    choice_index: usize,
) -> Result<bool, sqlx::Error> {
    let id_str = ulid::Ulid::generate().to_string();
    let created_at = chrono::Utc::now();
    let index = i32::try_from(choice_index).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;

    let mut tx = db.begin().await?;

    // Serialize the eligibility check with the JSON counter update, even for
    // concurrent votes for different choices on a single-choice poll.
    let multiple: bool = sqlx::query_scalar("SELECT multiple FROM polls WHERE id = $1 FOR UPDATE")
        .bind(poll_id)
        .fetch_one(&mut *tx)
        .await?;
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT 1 FROM poll_votes WHERE poll_id = $1 AND actor_id = $2
          AND (NOT $3 OR choice_index = $4))",
    )
    .bind(poll_id)
    .bind(actor_id)
    .bind(multiple)
    .bind(index)
    .fetch_one(&mut *tx)
    .await?;
    if duplicate {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO poll_votes (id, poll_id, actor_id, choice_index, created_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&id_str)
    .bind(poll_id)
    .bind(actor_id)
    .bind(index)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE polls
         SET choices = jsonb_set(
                choices,
                ARRAY[$2::int::text, 'votes'],
                to_jsonb(COALESCE((choices->($2::int))->>'votes', '0')::int + 1)
             )
         WHERE id = $1",
    )
    .bind(poll_id)
    .bind(index)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::queries::*, models::*};

    #[sqlx::test]
    #[ignore = "requires PostgreSQL with CREATE DATABASE"]
    async fn concurrent_votes_and_counters(db: Db) -> anyhow::Result<()> {
        let actor = Actor::new_local("poll".into(), None);
        create_actor(&db, &actor).await?;
        let mut note = Note::new(actor.id, None, NoteVisibility::Public);
        note.has_poll = true;
        let poll = Some((vec!["a".into(), "b".into()], false));
        notes::save_note(&db, &note, poll).await?;
        let id: String = sqlx::query_scalar("SELECT id FROM polls")
            .fetch_one(&db)
            .await?;
        let voter = actor.id.to_string();
        let (a, b) = tokio::join!(
            vote_poll(&db, &id, &voter, 0),
            vote_poll(&db, &id, &voter, 1)
        );
        assert_ne!(a?, b?);
        let votes: i32 = sqlx::query_scalar(
            "SELECT (choices->0->>'votes')::int + (choices->1->>'votes')::int FROM polls",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(votes, 1);
        let mut renote = Note::new(actor.id, None, NoteVisibility::Public);
        renote.renote_id = Some(note.id);
        create_note(&db, &renote).await?;
        assert_eq!(
            get_note_by_id(&db, &note.id).await?.unwrap().renote_count,
            1
        );
        notes::undo_renote(&db, actor.id, note.id).await?;
        assert_eq!(
            get_note_by_id(&db, &note.id).await?.unwrap().renote_count,
            0
        );
        assert_eq!(
            get_actor_by_id(&db, &actor.id).await?.unwrap().notes_count,
            1
        );
        delete_note(&db, &note.id).await?;
        delete_note(&db, &note.id).await?;
        assert_eq!(
            get_actor_by_id(&db, &actor.id).await?.unwrap().notes_count,
            0
        );
        Ok(())
    }
}
