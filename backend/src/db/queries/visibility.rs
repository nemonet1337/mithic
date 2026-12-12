//! All statements below use $1 for the optional viewer and "notes" for the row.
//! Keep the predicate static so SQLx checks SQL provenance and LIMIT runs after filtering.
use crate::db::Db;
use crate::models::{actor::ActorId, note::NoteId};

macro_rules! readable {
    () => {
        "(
          EXISTS (SELECT 1 FROM users a WHERE a.id = notes.actor_id AND NOT a.is_suspended)
          AND NOT EXISTS (
            SELECT 1 FROM blocks b
            WHERE (b.blocker_id = $1 AND b.blocked_id = notes.actor_id)
               OR (b.blocked_id = $1 AND b.blocker_id = notes.actor_id)
          )
          AND (
            notes.actor_id = $1
            OR notes.visibility IN ('public','home')
            OR (notes.visibility = 'specified' AND $1 = ANY(notes.visible_user_ids))
            OR (notes.visibility = 'followers' AND EXISTS (
                SELECT 1 FROM follows f WHERE f.follower_id = $1
                AND f.followee_id = notes.actor_id AND f.is_accepted
            ))
          )
        )"
    };
}
pub(crate) use readable;

// Mutes affect feeds, never direct reads.
macro_rules! unmuted {
    () => {
        "NOT EXISTS (SELECT 1 FROM mutes m WHERE m.muter_id = $1 AND m.muted_id = notes.actor_id AND (m.expires_at IS NULL OR m.expires_at > now()))"
    };
}
pub(crate) use unmuted;

pub(crate) async fn can_read(
    db: &Db,
    viewer: Option<ActorId>,
    id: NoteId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM notes WHERE id = $2 AND ",
        readable!(),
        ")"
    ))
    .bind(viewer.map(|id| id.to_string()))
    .bind(id.to_string())
    .fetch_one(db)
    .await
}

/// Revalidate an entire cached page in a single query, including embedded notes.
pub(crate) async fn filter_feed(
    db: &Db,
    viewer: Option<ActorId>,
    items: &mut Vec<shared::Note>,
) -> Result<(), sqlx::Error> {
    if items.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = items
        .iter()
        .flat_map(|n| {
            std::iter::once(n.id.as_str()).chain(n.renote.as_ref().map(|r| r.id.as_str()))
        })
        .collect();
    let allowed: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT id FROM notes WHERE id = ANY($2) AND ",
        readable!(),
        " AND ",
        unmuted!()
    ))
    .bind(viewer.map(|id| id.to_string()))
    .bind(ids)
    .fetch_all(db)
    .await?;
    let allowed: std::collections::HashSet<_> = allowed.into_iter().collect();
    items.retain(|n| {
        allowed.contains(&n.id) && n.renote.as_ref().is_none_or(|r| allowed.contains(&r.id))
    });
    Ok(())
}

/// Deleted rows can no longer be joined. Retain only the audience fields on the bus.
#[derive(Debug)]
pub(crate) struct DeletedAudience {
    pub author: ActorId,
    pub visibility: shared::NoteVisibility,
    pub recipients: Vec<String>,
}

impl DeletedAudience {
    pub(crate) async fn allowed(
        &self,
        db: &Db,
        viewer: &str,
        token: &str,
    ) -> Result<Option<bool>, sqlx::Error> {
        sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM (SELECT $3::text AS actor_id, $4::text AS visibility,
                $5::text[] AS visible_user_ids) AS notes WHERE ",
            readable!(),
            ")
             FROM users WHERE id = $1 AND token = $2 AND NOT is_suspended"
        ))
        .bind(viewer)
        .bind(token)
        .bind(self.author.to_string())
        .bind(crate::models::note::visibility_str(self.visibility))
        .bind(&self.recipients)
        .fetch_optional(db)
        .await
    }
}

/// One round trip for a frame, including revocation and any embedded renote.
/// None indicates a revoked session, Some(false) a filtered event.
pub(crate) async fn stream_access(
    db: &Db,
    viewer: &str,
    token: &str,
    ids: &[&str],
    sender: Option<&str>,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT NOT EXISTS (
            SELECT 1 FROM unnest($3::text[]) AS requested(id)
            WHERE NOT EXISTS (SELECT 1 FROM notes WHERE notes.id = requested.id AND ",
            readable!(), " AND ", unmuted!(), ")
        ) AND NOT EXISTS (
            SELECT 1 FROM blocks WHERE (blocker_id = $1 AND blocked_id = $4)
              OR (blocked_id = $1 AND blocker_id = $4)
        ) AND NOT EXISTS (SELECT 1 FROM mutes WHERE muter_id = $1 AND muted_id = $4 AND (expires_at IS NULL OR expires_at > now()))
        FROM users WHERE id = $1 AND token = $2 AND NOT is_suspended"
    )).bind(viewer).bind(token).bind(ids).bind(sender).fetch_optional(db).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::*;
    use crate::models::{
        Actor,
        note::{Note, NoteVisibility},
        notification::Notification,
    };

    #[sqlx::test]
    #[ignore = "requires PostgreSQL with CREATE DATABASE"]
    async fn visibility_across_delivery_paths(db: Db) -> anyhow::Result<()> {
        let author = Actor::new_local("author".into(), None);
        let mut viewer = Actor::new_local("viewer".into(), None);
        viewer.token = Some("session".into());
        create_actor(&db, &author).await?;
        create_actor(&db, &viewer).await?;
        let viewer = viewer.id;
        let author = author.id;
        let parent = Note::new(author, None, NoteVisibility::Public);
        create_note(&db, &parent).await?;
        let mut reply = Note::new(author, Some("text".into()), NoteVisibility::Followers);
        reply.reply_id = Some(parent.id);
        reply.tags.push("test".into());
        create_note(&db, &reply).await?;
        create_notification(&db, &Notification::mention(viewer, author, reply.id)).await?;
        let notif_id: String = sqlx::query_scalar("SELECT id FROM notifications")
            .fetch_one(&db)
            .await?;
        let who = viewer.to_string();
        let id = reply.id.to_string();
        assert!(can_read(&db, None, parent.id).await?);
        assert!(!can_read(&db, None, reply.id).await?);
        assert!(can_read(&db, Some(author), reply.id).await?);
        assert!(get_note_replies(&db, &parent.id, None, 5).await?.is_empty());
        assert!(get_trending_tags(&db, 10).await?.is_empty());
        for accepted in [false, true] {
            follow_user(&db, &viewer, &author, accepted).await?;
            assert_eq!(can_read(&db, Some(viewer), reply.id).await?, accepted);
            assert_eq!(
                notifications::can_deliver(&db, viewer, &notif_id).await?,
                accepted
            );
            assert_eq!(
                stream_access(&db, &who, "session", &[&id], None).await?,
                Some(accepted)
            );
            assert_eq!(
                get_notifications(&db, &viewer, 10).await?.len(),
                usize::from(accepted)
            );
            assert_eq!(
                get_note_replies(&db, &parent.id, Some(viewer), 10)
                    .await?
                    .len(),
                usize::from(accepted)
            );
            assert_eq!(
                get_notes_by_tag(&db, "test", Some(viewer), 10).await?.len(),
                usize::from(accepted)
            );
        }
        assert_eq!(
            get_home_timeline(&db, &viewer, 10, None, None).await?.len(),
            2
        );
        assert_eq!(
            stream_access(&db, &who, "revoked", &[&id], None).await?,
            None
        );
        let mut dm = Note::new(author, None, NoteVisibility::Specified);
        create_note(&db, &dm).await?;
        assert!(!can_read(&db, Some(viewer), dm.id).await?);
        assert_eq!(
            stream_access(&db, &who, "session", &[&id, &dm.id.to_string()], None).await?,
            Some(false)
        );
        let event = crate::events::StreamBroadcast::deleted(&dm);
        delete_note(&db, &dm.id).await?;
        assert_eq!(
            event
                .deleted_audience
                .as_ref()
                .unwrap()
                .allowed(&db, &who, "session")
                .await?,
            Some(false)
        );
        dm.id = ulid::Ulid::generate();
        dm.visible_user_ids.push(viewer);
        create_note(&db, &dm).await?;
        assert!(can_read(&db, Some(viewer), dm.id).await?);
        mute_user(&db, &viewer, &author).await?;
        assert!(!notifications::can_deliver(&db, viewer, &notif_id).await?);
        assert!(can_read(&db, Some(viewer), reply.id).await?);
        assert!(
            get_home_timeline(&db, &viewer, 10, None, None)
                .await?
                .is_empty()
        );
        assert_eq!(
            stream_access(&db, &who, "session", &[&id], None).await?,
            Some(false)
        );
        unmute_user(&db, &viewer, &author).await?;
        block_user(&db, &author, &viewer).await?;
        assert!(!can_read(&db, Some(viewer), parent.id).await?);
        assert!(!can_read(&db, Some(viewer), dm.id).await?);
        Ok(())
    }
}
