//! ActivityPub §5.6. A mention tag is not a delivery address.
use crate::{
    db::Db,
    models::{Note, NoteVisibility},
};
use serde_json::Value;

fn addresses<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    value
        .get(key)
        .into_iter()
        .flat_map(|v| match v {
            Value::Array(items) => items.as_slice(),
            _ => std::slice::from_ref(v),
        })
        .filter_map(|v| v.as_str().or_else(|| v.get("id")?.as_str()))
}

fn public(id: &str) -> bool {
    matches!(
        id,
        "https://www.w3.org/ns/activitystreams#Public" | "as:Public" | "Public"
    )
}

fn recipients(value: &Value) -> impl Iterator<Item = &str> {
    ["to", "cc", "audience"]
        .into_iter()
        .flat_map(|key| addresses(value, key))
}

fn audience<'a>(
    activity: &'a Value,
    object: &'a Value,
    actor: &str,
) -> (NoteVisibility, &'a Value) {
    // Prefer explicit object addressing. Never promote malformed/empty addressing.
    let source = if ["to", "cc", "audience", "bto", "bcc"]
        .iter()
        .any(|k| object.get(k).is_some())
    {
        object
    } else {
        activity
    };
    let followers = format!("{}/followers", actor.trim_end_matches('/'));
    let visibility =
        if addresses(source, "to").any(public) || addresses(source, "audience").any(public) {
            NoteVisibility::Public
        } else if addresses(source, "cc").any(public) {
            NoteVisibility::Home
        } else if recipients(source).any(|id| id == followers) {
            NoteVisibility::Followers
        } else {
            NoteVisibility::Specified
        };
    (visibility, source)
}

pub(crate) async fn apply(
    db: &Db,
    note: &mut Note,
    activity: &Value,
    object: &Value,
    actor: &str,
) -> anyhow::Result<()> {
    let (visibility, source) = audience(activity, object, actor);
    note.visibility = visibility;
    note.visible_user_ids.clear();
    if visibility == NoteVisibility::Specified {
        let uris: Vec<_> = recipients(source).collect();
        if !uris.is_empty() {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM users WHERE host IS NULL AND uri = ANY($1) AND NOT is_suspended",
            )
            .bind(uris)
            .fetch_all(db)
            .await?;
            note.visible_user_ids = ids
                .into_iter()
                .map(|id| id.parse())
                .collect::<Result<_, _>>()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn resolves_addressing_without_promoting_mentions() {
        let actor = "https://example.org/u/a";
        let envelope = json!({"to": ["https://www.w3.org/ns/activitystreams#Public"]});
        for (object, expected) in [
            (json!({}), NoteVisibility::Public),
            (json!({"to":{"id":"as:Public"}}), NoteVisibility::Public),
            (json!({"cc":"Public"}), NoteVisibility::Home),
            (
                json!({"to":[format!("{actor}/followers")]}),
                NoteVisibility::Followers,
            ),
            (json!({"to":[]}), NoteVisibility::Specified),
            (
                json!({"to":"https://example.org/u/b"}),
                NoteVisibility::Specified,
            ),
        ] {
            assert_eq!(audience(&envelope, &object, actor).0, expected);
        }
        assert_eq!(
            audience(&Value::Null, &json!({"tag":[{"type":"Mention"}]}), actor).0,
            NoteVisibility::Specified
        );
    }
}
