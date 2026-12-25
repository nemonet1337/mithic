-- Run with psql -X -v ON_ERROR_STOP=1 -f scripts/audit_remote_public.sql
-- on a read replica. Aggregates only. Never infer recipients from mentions.
BEGIN READ ONLY;
SET LOCAL statement_timeout = '30s';
WITH candidates AS (
    SELECT n.id, n.uri, n.host, n.visible_user_ids
    FROM notes n JOIN users u ON u.id = n.actor_id
    WHERE n.visibility = 'public' AND (n.host IS NOT NULL OR u.host IS NOT NULL)
)
SELECT count(*) AS remote_public,
       count(*) FILTER (WHERE uri IS NULL) AS missing_uri,
       count(*) FILTER (WHERE cardinality(visible_user_ids) > 0) AS explicit_recipient_metadata,
       count(*) FILTER (WHERE host IS NULL) AS missing_note_host,
       count(*) FILTER (WHERE EXISTS (SELECT 1 FROM activities a WHERE a.note_id = candidates.id)) AS linked_activity
FROM candidates;
ROLLBACK;
