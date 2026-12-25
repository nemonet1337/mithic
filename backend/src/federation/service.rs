use std::collections::HashMap;
use std::sync::Arc;

use apalis::prelude::*;
use dashmap::DashMap;
use reqwest::Client;
use rsa::RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use tokio::sync::{RwLock, Semaphore};
use tracing::{error, info, warn};

use crate::federation::http_sig;

use crate::db::{Db, RedisClient};
use crate::models::Actor;

/// 最終的に断念した配送 (LPUSH 先)
pub const DLQ_KEY: &str = "federation:dlq";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ActivityDelivery {
    pub inbox_url: String,
    pub activity: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct FederationService {
    db: Db,
    redis: RedisClient,
    storage: apalis_redis::RedisStorage<ActivityDelivery>,
    http_client: Client,
    instance_url: String,
    /// actor URI → パース済み秘密鍵のプロセス内キャッシュ
    key_cache: Arc<RwLock<HashMap<String, Arc<RsaPrivateKey>>>>,
    /// ホスト単位の同時接続制限セマフォ (default: 6並列)
    host_semaphores: Arc<DashMap<String, Arc<Semaphore>>>,
}

#[derive(Debug)]
struct DeliveryStatus(reqwest::StatusCode);

impl DeliveryStatus {
    fn permanent(&self) -> bool {
        matches!(self.0.as_u16(), 400 | 404 | 405 | 410 | 413 | 415 | 422)
    }
}

impl std::fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Inbox HTTP status {}", self.0)
    }
}
impl std::error::Error for DeliveryStatus {}

impl FederationService {
    pub fn new(
        db: Db,
        redis: RedisClient,
        storage: apalis_redis::RedisStorage<ActivityDelivery>,
        http_client: Client,
        instance_url: String,
    ) -> Self {
        Self {
            db,
            redis,
            storage,
            http_client,
            instance_url,
            key_cache: Arc::new(RwLock::new(HashMap::new())),
            host_semaphores: Arc::new(DashMap::new()),
        }
    }

    /// Get or create a semaphore for a host (6 concurrent connections max)
    fn get_host_semaphore(&self, host: &str) -> Arc<Semaphore> {
        self.host_semaphores
            .entry(host.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(6)))
            .clone()
    }

    /// public のみ連合へ配送する (home/followers/specified は配送しない)
    pub fn should_deliver(visibility: &str) -> bool {
        visibility == "public"
    }

    pub async fn queue_delivery(
        &self,
        activity: serde_json::Value,
        inbox_urls: Vec<String>,
    ) -> anyhow::Result<()> {
        if inbox_urls.is_empty() {
            return Ok(());
        }
        let mut storage = self.storage.clone();
        let mut failure = None;
        for inbox_url in inbox_urls {
            let delivery = ActivityDelivery {
                inbox_url,
                activity: activity.clone(),
            };
            if let Err(e) = storage.push(delivery).await {
                failure = Some(e);
            }
        }
        failure.map_or(Ok(()), |e| Err(e.into()))
    }

    /// 秘密鍵 PEM をパースしキャッシュする
    async fn signing_key_for(&self, actor: &Actor) -> anyhow::Result<Arc<RsaPrivateKey>> {
        let key_id = actor
            .uri
            .clone()
            .unwrap_or_else(|| actor.actor_uri(&self.instance_url));

        if let Some(key) = self.key_cache.read().await.get(&key_id) {
            return Ok(key.clone());
        }

        let pem = actor
            .private_key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Actor has no private key"))?;

        let key = RsaPrivateKey::from_pkcs8_pem(pem)
            .or_else(|_| RsaPrivateKey::from_pkcs1_pem(pem))
            .map_err(|e| anyhow::anyhow!("Failed to parse private key: {e}"))?;
        let key = Arc::new(key);

        self.key_cache.write().await.insert(key_id, key.clone());
        Ok(key)
    }

    pub async fn deliver_signed(
        &self,
        inbox_url: &str,
        activity: &serde_json::Value,
        actor: &Actor,
    ) -> anyhow::Result<()> {
        crate::ssrf::validate_public_url(inbox_url)?;

        let actor_uri = actor
            .uri
            .clone()
            .unwrap_or_else(|| actor.actor_uri(&self.instance_url));
        let key_id = format!("{actor_uri}#main-key");

        let body = serde_json::to_vec(activity)?;
        let parsed_url = url::Url::parse(inbox_url)?;
        let path = parsed_url.path().to_string();
        let host = parsed_url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid inbox URL: no host"))?
            .to_string();

        // Host-level semaphore for concurrent connection limiting
        let semaphore = self.get_host_semaphore(&host);
        let _permit = semaphore.acquire().await?;

        let private_key = self.signing_key_for(actor).await?;
        let signed = http_sig::sign_post(&private_key, &key_id, &path, &host, &body);

        let response = self
            .http_client
            .post(inbox_url)
            .header("Content-Type", "application/activity+json")
            .header("Accept", "application/activity+json")
            .header("Date", signed.date)
            .header("Digest", signed.digest)
            .header("Signature", signed.signature_header)
            .header("Host", host)
            .body(body)
            .send()
            .await;

        let response = response.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(DeliveryStatus(response.status()).into());
        }
        Ok(())
    }

    pub async fn broadcast_to_followers(
        &self,
        activity: serde_json::Value,
        actor_id: &str,
        _actor: &Actor,
    ) -> anyhow::Result<()> {
        info!("Broadcasting activity to followers of {}", actor_id);

        // フォローグラフからリモートフォロワーの inbox を取得し、
        // sharedInbox 単位でグルーピングして同一インスタンスへは1回だけ配送する
        let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT u.inbox, u.shared_inbox
             FROM follows f JOIN users u ON u.id = f.follower_id
             WHERE f.followee_id = $1 AND f.is_accepted AND u.host IS NOT NULL
               AND NOT u.is_suspended AND NOT EXISTS (
                 SELECT 1 FROM blocks WHERE (blocker_id = $1 AND blocked_id = u.id)
                 OR (blocked_id = $1 AND blocker_id = u.id))",
        )
        .bind(actor_id)
        .fetch_all(&self.db)
        .await
        .map_err(|e| {
            error!("Failed to fetch followers: {}", e);
            anyhow::anyhow!("Database error: {}", e)
        })?;

        if rows.is_empty() {
            info!("No remote followers to broadcast to");
            return Ok(());
        }

        let mut unique_inboxes: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for (inbox, shared_inbox) in rows {
            if let Some(target) = shared_inbox.or(inbox) {
                unique_inboxes.insert(target);
            }
        }

        info!("Broadcasting to {} unique inboxes", unique_inboxes.len());
        self.queue_delivery(activity, unique_inboxes.into_iter().collect())
            .await?;
        Ok(())
    }

    /// 全 accepted リレーへノートアクティビティを配送
    pub async fn fanout_to_relays(&self, activity: &serde_json::Value) -> anyhow::Result<()> {
        info!("Fanning out activity to relays");

        let accepted_relays = crate::db::queries::get_accepted_relays(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch accepted relays: {}", e))?;

        if accepted_relays.is_empty() {
            info!("No accepted relays to fan out to");
            return Ok(());
        }

        let inbox_urls: Vec<String> = accepted_relays.into_iter().map(|r| r.inbox).collect();

        info!("Fanning out to {} relay inboxes", inbox_urls.len());
        self.queue_delivery(activity.clone(), inbox_urls).await
    }

    /// 自インスタンスに関係あるノートのみ保存するか判定。
    /// - ローカルユーザーがリモート作者をフォローしている
    /// - またはローカルユーザーがメンションされている
    ///
    /// いずれでもない場合は保存しない (ディスク爆発防止)。
    pub async fn should_persist_note(
        &self,
        remote_actor_uri: &str,
        mention_usernames: &[String],
    ) -> anyhow::Result<bool> {
        // メンションにローカルユーザーがいるか
        if !mention_usernames.is_empty() {
            let lowers: Vec<String> = mention_usernames
                .iter()
                .map(|u| u.trim_start_matches('@').to_lowercase())
                .collect();
            let c: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM users WHERE username_lower = ANY($1) AND host IS NULL",
            )
            .bind(&lowers)
            .fetch_one(&self.db)
            .await?;
            if c > 0 {
                return Ok(true);
            }
        }

        // ローカル誰かがこのリモートアクターをフォローしているか
        let c: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM follows f
             JOIN users follower ON follower.id = f.follower_id
             JOIN users followee ON followee.id = f.followee_id
             WHERE followee.uri = $1 AND f.is_accepted AND follower.host IS NULL AND NOT follower.is_suspended",
        )
        .bind(remote_actor_uri)
        .fetch_one(&self.db)
        .await?;
        Ok(c > 0)
    }

    /// 長期稼働時のメモリ成長を抑えるため、鍵キャッシュとホストセマフォを定期クリアする。
    /// サーバー起動時に `tokio::spawn` で呼ぶこと。
    pub fn spawn_cache_janitor(&self) {
        let key_cache = self.key_cache.clone();
        let host_semaphores = self.host_semaphores.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                interval.tick().await;
                let mut keys = key_cache.write().await;
                let key_n = keys.len();
                keys.clear();
                drop(keys);
                let host_n = host_semaphores.len();
                host_semaphores.retain(|_, sem| Arc::strong_count(sem) > 1);
                if key_n > 0 || host_n > 0 {
                    info!(
                        "Federation cache janitor cleared key_cache={key_n} host_semaphores={host_n}"
                    );
                }
            }
        });
    }

    pub async fn send_accept_follow(
        &self,
        follower_inbox: &str,
        follower_actor_id: &str,
        local_actor: &Actor,
    ) -> anyhow::Result<()> {
        info!("Sending Accept Follow to {}", follower_inbox);

        let local_actor_uri = local_actor
            .uri
            .clone()
            .unwrap_or_else(|| local_actor.actor_uri(&self.instance_url));

        let accept_activity = serde_json::json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{}#accepts/{}", local_actor_uri, ulid::Ulid::generate()),
            "type": "Accept",
            "actor": local_actor_uri,
            "object": {
                "type": "Follow",
                "actor": follower_actor_id,
                "object": local_actor_uri
            }
        });

        self.deliver_signed(follower_inbox, &accept_activity, local_actor)
            .await
    }

    pub async fn send_reject_follow(
        &self,
        follower_inbox: &str,
        follower_actor_id: &str,
        local_actor: &Actor,
    ) -> anyhow::Result<()> {
        info!("Sending Reject Follow to {}", follower_inbox);

        let local_actor_uri = local_actor
            .uri
            .clone()
            .unwrap_or_else(|| local_actor.actor_uri(&self.instance_url));

        let reject_activity = serde_json::json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{}#rejects/{}", local_actor_uri, ulid::Ulid::generate()),
            "type": "Reject",
            "actor": local_actor_uri,
            "object": {
                "type": "Follow",
                "actor": follower_actor_id,
                "object": local_actor_uri
            }
        });

        self.deliver_signed(follower_inbox, &reject_activity, local_actor)
            .await
    }

    /// リモートアクターを取得し JSON-LD を `Actor` へ変換する (TODO Phase F3)
    pub async fn fetch_remote_actor(&self, actor_url: &str) -> anyhow::Result<Option<Actor>> {
        // スキーム限定 + 取得 JSON の id 一致でなりすましを防ぐ
        let response = crate::ssrf::public_get(
            &self.http_client,
            actor_url,
            "application/activity+json",
            std::time::Duration::from_secs(30),
        )
        .await?;
        if !response.status().is_success() {
            return Ok(None);
        }

        let body = crate::ssrf::read_body_limited(response, 1_048_576).await?;
        let data: serde_json::Value = serde_json::from_slice(&body)?;
        let id = data
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Remote actor missing id"))?;
        if id != actor_url {
            anyhow::bail!("Remote actor id does not match fetch URL");
        }
        Ok(parse_remote_actor(&data))
    }

    fn to_apalis_error(&self, err: anyhow::Error) -> apalis::prelude::Error {
        let box_err: Box<dyn std::error::Error + Send + Sync> = err.into();
        apalis::prelude::Error::Failed(std::sync::Arc::new(box_err))
    }

    pub async fn process_delivery_task(
        &self,
        job: ActivityDelivery,
    ) -> Result<(), apalis::prelude::Error> {
        let inbox_url = &job.inbox_url;
        let activity = &job.activity;

        let parsed_url = url::Url::parse(inbox_url)
            .map_err(|e| self.to_apalis_error(anyhow::anyhow!("Invalid inbox URL: {e}")))?;
        let host = parsed_url
            .host_str()
            .ok_or_else(|| self.to_apalis_error(anyhow::anyhow!("Invalid inbox URL: no host")))?;

        // Dead Inbox Circuit Breaker (P-G8 / P-G9)
        if self.is_inbox_dead(host).await {
            warn!("Skipping delivery to dead inbox host: {}", host);
            self.push_dlq(&job)
                .await
                .map_err(|e| self.to_apalis_error(e))?;
            return Ok(());
        }

        let actor_id = activity
            .get("actor")
            .and_then(|v| v.as_str())
            .ok_or_else(|| self.to_apalis_error(anyhow::anyhow!("Missing actor in activity")))?;

        let actor = crate::db::queries::get_actor_by_uri(&self.db, actor_id)
            .await
            .map_err(|e| self.to_apalis_error(e))?
            .ok_or_else(|| self.to_apalis_error(anyhow::anyhow!("Delivery actor not found")))?;
        if actor.is_suspended || actor.is_remote() {
            return Ok(());
        }

        match self.deliver_signed(inbox_url, activity, &actor).await {
            Ok(_) => {
                self.clear_inbox_dead(host).await;
                Ok(())
            }
            Err(e) => {
                warn!("Delivery to {host} failed: {e}");
                if e.downcast_ref::<DeliveryStatus>()
                    .is_some_and(DeliveryStatus::permanent)
                {
                    self.push_dlq(&job)
                        .await
                        .map_err(|e| self.to_apalis_error(e))?;
                    return Ok(());
                }
                self.handle_delivery_failure(host).await;
                // デッド inbox または繰り返し失敗時は DLQ に残す
                if self.is_inbox_dead(host).await {
                    self.push_dlq(&job)
                        .await
                        .map_err(|e| self.to_apalis_error(e))?;
                    return Ok(());
                }
                Err(self.to_apalis_error(e))
            }
        }
    }

    /// 配送を諦めたジョブを DLQ へ残す
    async fn push_dlq(&self, job: &ActivityDelivery) -> anyhow::Result<()> {
        let mut conn = self.redis.manager();
        let payload = serde_json::to_string(job)?;
        redis::cmd("LPUSH")
            .arg(DLQ_KEY)
            .arg(payload)
            .query_async::<()>(&mut conn)
            .await?;
        Ok(())
    }

    async fn is_inbox_dead(&self, host: &str) -> bool {
        let mut conn = self.redis.manager();
        let key = format!("dead_inbox:{}", host);
        redis::cmd("EXISTS")
            .arg(&key)
            .query_async::<i32>(&mut conn)
            .await
            .unwrap_or(0)
            == 1
    }

    async fn clear_inbox_dead(&self, host: &str) {
        let mut conn = self.redis.manager();
        let key_dead = format!("dead_inbox:{}", host);
        let key_fail = format!("inbox_failures:{}", host);
        let _: Result<(), _> = redis::cmd("DEL")
            .arg(&key_dead)
            .arg(&key_fail)
            .query_async(&mut conn)
            .await;
    }

    async fn handle_delivery_failure(&self, host: &str) {
        let mut conn = self.redis.manager();
        let key_fail = format!("inbox_failures:{}", host);
        let key_dead = format!("dead_inbox:{}", host);

        let failures: i32 = match redis::cmd("INCR")
            .arg(&key_fail)
            .query_async::<i32>(&mut conn)
            .await
        {
            Ok(val) => val,
            Err(e) => {
                warn!("Failed to increment inbox failure count: {}", e);
                return;
            }
        };

        if failures >= 5 {
            warn!(
                "Inbox host {} failed {} times. Marking as dead for 1 hour.",
                host, failures
            );
            // 1時間 (3600秒) 配送をブロック
            let _: Result<(), _> = redis::cmd("SET")
                .arg(&key_dead)
                .arg("1")
                .arg("EX")
                .arg(3600)
                .query_async(&mut conn)
                .await;
        }
    }
}

/// ActivityPub Person JSON-LD を `Actor` (Remote) へ変換する。
/// 呼び出し元で `data["id"]` と取得 URL の一致を検証すること。
pub fn parse_remote_actor(data: &serde_json::Value) -> Option<Actor> {
    let uri = data.get("id")?.as_str()?.to_string();
    let username = data
        .get("preferredUsername")
        .and_then(|v| v.as_str())
        .map(String::from)?;
    let host = url::Url::parse(&uri).ok()?.host_str()?.to_string();

    let mut actor = Actor::new_remote(
        username,
        data.get("name").and_then(|v| v.as_str()).map(String::from),
        host,
        uri,
    );
    actor.bio = data
        .get("summary")
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.inbox = data.get("inbox").and_then(|v| v.as_str()).map(String::from);
    actor.shared_inbox = data
        .get("endpoints")
        .and_then(|e| e.get("sharedInbox"))
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.avatar_url = data
        .get("icon")
        .and_then(|i| i.get("url"))
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.banner_url = data
        .get("image")
        .and_then(|i| i.get("url"))
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.public_key = data
        .get("publicKey")
        .and_then(|k| k.get("publicKeyPem"))
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.is_locked = data
        .get("manuallyApprovesFollowers")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    actor.is_bot = data.get("type").and_then(|v| v.as_str()) == Some("Service");
    actor.is_cat = data.get("isCat").and_then(|v| v.as_bool()).unwrap_or(false);
    actor.followed_message = data
        .get("_misskey_followedMessage")
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.birthday = data
        .get("vcard:bday")
        .and_then(|v| v.as_str())
        .map(String::from);
    actor.location = data.get("location").and_then(|l| {
        l.as_str()
            .map(String::from)
            .or_else(|| l.get("name").and_then(|n| n.as_str()).map(String::from))
    });
    if let Some(arr) = data.get("attachment").and_then(|a| a.as_array()) {
        actor.fields = arr
            .iter()
            .filter(|t| t.get("type").and_then(|x| x.as_str()) == Some("PropertyValue"))
            .filter_map(|t| {
                Some(crate::models::actor::ProfileField {
                    name: t.get("name")?.as_str()?.to_string(),
                    value: t.get("value")?.as_str()?.to_string(),
                })
            })
            .filter(|f| !f.name.is_empty())
            .take(16)
            .collect();
    }

    Some(actor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_remote_actor_extracts_fields() {
        let data = serde_json::json!({
            "id": "https://example.com/users/alice",
            "type": "Person",
            "preferredUsername": "alice",
            "name": "Alice",
            "summary": "hello",
            "inbox": "https://example.com/users/alice/inbox",
            "endpoints": { "sharedInbox": "https://example.com/inbox" },
            "publicKey": {
                "id": "https://example.com/users/alice#main-key",
                "publicKeyPem": "-----BEGIN PUBLIC KEY-----..."
            },
            "icon": { "type": "Image", "url": "https://example.com/avatar.png" }
        });

        let actor = parse_remote_actor(&data).expect("should parse");
        assert_eq!(actor.username, "alice");
        assert_eq!(actor.host.as_deref(), Some("example.com"));
        assert_eq!(
            actor.uri.as_deref(),
            Some("https://example.com/users/alice")
        );
        assert_eq!(
            actor.inbox.as_deref(),
            Some("https://example.com/users/alice/inbox")
        );
        assert_eq!(
            actor.shared_inbox.as_deref(),
            Some("https://example.com/inbox")
        );
        assert!(actor.public_key.is_some());
        assert!(actor.is_remote());
    }

    #[test]
    fn classifies_delivery_status() {
        use reqwest::StatusCode;
        assert!(super::DeliveryStatus(StatusCode::GONE).permanent());
        for code in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::BAD_GATEWAY,
        ] {
            assert!(!super::DeliveryStatus(code).permanent());
        }
    }

    #[test]
    fn should_deliver_only_public() {
        assert!(FederationService::should_deliver("public"));
        assert!(!FederationService::should_deliver("home"));
        assert!(!FederationService::should_deliver("followers"));
        assert!(!FederationService::should_deliver("specified"));
    }
}
