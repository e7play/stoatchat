//! Headscale provider: our OWN control plane, spoken to through the Headscale
//! REST API v1 (verified against v0.29.8; see docs/headscale-plan.md).
//!
//! Room = Headscale user `e7-room-<channel id>`. A member joins with a single-use
//! preauth key and the fixed hostname `e7-<user id>`, which is how nodes are
//! mapped back to users. Isolation between rooms is a regenerated ACL policy:
//! every room user may only talk to itself (anything not listed is denied).
//!
//! Secrets: the api key arrives decrypted (`e7::crypto`); this crate never stores it.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::{HeadscaleJoin, JoinBundle, NetworkHandle, Node, NodeHealth, ProviderType};
use crate::provider::{MemberStatus, NetworkProvider};

pub const ROOM_USER_PREFIX: &str = "e7-room-";
const MEMBER_HOSTNAME_PREFIX: &str = "e7-";

/// One pooled HTTP client for every provider instance (timeouts are per client).
static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client")
});

/// Serialises ACL policy regeneration (create / delete / reconcile) so two
/// concurrent rooms cannot overwrite each other's rules.
static POLICY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct HeadscaleProvider {
    node: Node,
    api_key: String,
    /// API base without trailing slash, e.g. "http://headscale:8080".
    base: String,
}

// ---------------------------------------------------------------------------
// Pure helpers

/// "http://Host:8080/" -> "http://host:8080"; only http(s) is accepted.
pub fn normalize_base(url: &str) -> Result<String, String> {
    let trimmed = url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) || trimmed.len() < "http://x".len() {
        return Err(format!("Headscale url 必须是 http(s)://…，收到 {url:?}"));
    }
    Ok(trimmed.to_string())
}

/// Hostname a member's client registers with: "e7-<user id>" ([a-z0-9-], <= 63 chars).
/// Derived from the user id (not the name) so it is unique and stable, which is
/// what the server uses to find the member's node in Headscale.
pub fn member_hostname(user_id: &str) -> String {
    let clean: String = user_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let mut host = format!("{MEMBER_HOSTNAME_PREFIX}{clean}");
    host.truncate(63);
    host
}

fn is_member_hostname(hostname: &str, user_id: &str) -> bool {
    let want = member_hostname(user_id);
    // Headscale keeps `name` as requested and bumps `given_name` to "<name>-N" on a collision.
    hostname == want || (hostname.starts_with(&format!("{want}-")) && hostname[want.len() + 1..].chars().all(|c| c.is_ascii_digit()))
}

/// The ACL policy for the given room users (JSON text, as Headscale stores it).
pub fn acl_policy(room_users: &[String]) -> String {
    let acls: Vec<Value> = room_users
        .iter()
        .map(|user| {
            json!({
                "action": "accept",
                "src": [format!("{user}@")],
                "dst": [format!("{user}@:*")],
            })
        })
        .collect();
    json!({ "acls": acls }).to_string()
}

/// Key expiry (RFC3339) for a fresh preauth key: now + E7_HEADSCALE_KEY_TTL_HOURS (default 1).
pub fn key_expiration() -> String {
    let hours: i64 = std::env::var("E7_HEADSCALE_KEY_TTL_HOURS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|h| *h > 0)
        .unwrap_or(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso8601_timestamp::Timestamp::UNIX_EPOCH
        .checked_add(iso8601_timestamp::Duration::seconds(now + hours * 3600))
        .unwrap_or_else(iso8601_timestamp::Timestamp::now_utc)
        .format()
        .to_string()
}

/// Ephemeral nodes (removed 30 min after going offline) when E7_HEADSCALE_EPHEMERAL=1.
pub fn ephemeral_nodes() -> bool {
    matches!(std::env::var("E7_HEADSCALE_EPHEMERAL").as_deref(), Ok("1") | Ok("true"))
}

/// Newest / online node first: the one that represents the member.
fn rank(node: &HsNode) -> (bool, String, String) {
    (node.online, node.last_seen.clone().unwrap_or_default(), node.created_at.clone().unwrap_or_default())
}

fn expired(node: &HsNode) -> bool {
    node.expiry
        .as_deref()
        .and_then(iso8601_timestamp::Timestamp::parse)
        .map(|ts| std::time::SystemTime::from(ts) < std::time::SystemTime::now())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// API types (subset)

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct HsUser {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct HsNode {
    pub id: String,
    pub name: String,
    /// Headscale bumps this to "<name>-N" when the hostname is taken; `name` is kept as requested.
    #[serde(rename = "givenName", default)]
    pub given_name: Option<String>,
    pub user: HsUser,
    /// "100.64.0.1" (v4 first), "fd7a:115c:a1e0::1"
    #[serde(rename = "ipAddresses", default)]
    pub ip_addresses: Vec<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(rename = "lastSeen", default)]
    pub last_seen: Option<String>,
    #[serde(default)]
    pub expiry: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<String>,
}

impl HsNode {
    pub fn virtual_ip(&self) -> Option<String> {
        self.ip_addresses
            .iter()
            .map(|ip| ip.split('/').next().unwrap_or(ip).to_string())
            .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
    }

    fn belongs_to(&self, user_id: &str) -> bool {
        is_member_hostname(&self.name, user_id)
            || self.given_name.as_deref().is_some_and(|g| is_member_hostname(g, user_id))
    }

    /// Hostname the client asked for: `given_name` minus the "-N" Headscale appends on a collision.
    fn requested_host(&self) -> &str {
        self.given_name.as_deref().unwrap_or(&self.name).rsplit_once('-').map_or(
            self.given_name.as_deref().unwrap_or(&self.name),
            |(base, suffix)| if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) { base } else { self.given_name.as_deref().unwrap_or(&self.name) },
        )
    }
}

impl HeadscaleProvider {
    /// `api_key` must already be decrypted.
    pub fn new(node: Node, api_key: String) -> Result<Self, String> {
        let base = normalize_base(node.url.as_deref().ok_or("Headscale 节点缺少 url")?)?;
        if api_key.trim().is_empty() {
            return Err("Headscale 节点缺少 api key".into());
        }
        // Validate the client-facing url too, at construction time, so a bad
        // record fails loudly on /node test instead of at the first join.
        login_server_of(&node)?;
        Ok(Self { node, api_key: api_key.trim().to_string(), base })
    }

    /// `--login-server` handed to members: login_server when set, else the api url.
    pub fn login_server(&self) -> Result<String, String> {
        login_server_of(&self.node)
    }

    // -- HTTP -----------------------------------------------------------------

    async fn request(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let mut request = CLIENT
            .request(method, format!("{}{}", self.base, path))
            .bearer_auth(&self.api_key)
            .header("Accept", "application/json");
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| format!("Headscale {path}: {e}"))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| format!("Headscale {path}: body: {e}"))?;
        if !status.is_success() {
            // Headscale errors are {"code":2,"message":"…"}; a bad key is plain "Unauthorized".
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_string))
                .unwrap_or_else(|| text.trim().chars().take(200).collect());
            return Err(format!("Headscale {path}: HTTP {} {message}", status.as_u16()));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("Headscale {path}: json: {e}"))
    }

    async fn list_users(&self) -> Result<Vec<HsUser>, String> {
        #[derive(Deserialize)]
        struct Users {
            #[serde(default)]
            users: Vec<HsUser>,
        }
        Ok(self
            .request(reqwest::Method::GET, "/api/v1/user", None)
            .await?
            .serde_into::<Users>()?
            .users)
    }

    async fn create_user(&self, name: &str, display_name: &str) -> Result<HsUser, String> {
        #[derive(Deserialize)]
        struct Created {
            user: HsUser,
        }
        Ok(self
            .request(
                reqwest::Method::POST,
                "/api/v1/user",
                Some(&json!({ "name": name, "displayName": display_name })),
            )
            .await?
            .serde_into::<Created>()?
            .user)
    }

    /// Create the room user, or reuse it when a previous delete did not happen.
    async fn ensure_user(&self, name: &str, display_name: &str) -> Result<HsUser, String> {
        match self.create_user(name, display_name).await {
            Ok(user) => Ok(user),
            Err(error) => {
                let existing = self.list_users().await?.into_iter().find(|u| u.name == name);
                match existing {
                    Some(user) => {
                        log::warn!("e7: headscale user {name} already exists, reusing ({error})");
                        Ok(user)
                    }
                    None => Err(error),
                }
            }
        }
    }

    async fn delete_user(&self, id: &str) -> Result<(), String> {
        match self.request(reqwest::Method::DELETE, &format!("/api/v1/user/{id}"), None).await {
            Ok(_) => Ok(()),
            // Already gone (or never created): the room is deleted either way.
            Err(e) if e.contains("not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub async fn list_nodes(&self, user_id: Option<&str>) -> Result<Vec<HsNode>, String> {
        #[derive(Deserialize)]
        struct Nodes {
            #[serde(default)]
            nodes: Vec<HsNode>,
        }
        let path = match user_id {
            Some(id) => format!("/api/v1/node?userId={id}"),
            None => "/api/v1/node".to_string(),
        };
        Ok(self.request(reqwest::Method::GET, &path, None).await?.serde_into::<Nodes>()?.nodes)
    }

    async fn delete_node(&self, id: &str) -> Result<(), String> {
        self.request(reqwest::Method::DELETE, &format!("/api/v1/node/{id}"), None)
            .await
            .map(|_| ())
    }

    async fn create_preauth_key(&self, user_id: &str, expiration: &str) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Created {
            #[serde(rename = "preAuthKey")]
            key: Key,
        }
        #[derive(Deserialize)]
        struct Key {
            key: String,
        }
        let value = json!({
            "user": user_id,
            "reusable": false,
            "ephemeral": ephemeral_nodes(),
            "expiration": expiration,
        });
        Ok(self
            .request(reqwest::Method::POST, "/api/v1/preauthkey", Some(&value))
            .await?
            .serde_into::<Created>()?
            .key
            .key)
    }

    pub async fn get_policy(&self) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Policy {
            policy: String,
        }
        Ok(self.request(reqwest::Method::GET, "/api/v1/policy", None).await?.serde_into::<Policy>()?.policy)
    }

    /// Regenerate the isolation policy from the control plane's own user list:
    /// every `e7-room-*` user may only reach itself. Fail-closed: a room that is
    /// missing from the policy cannot talk at all; the health loop re-syncs it.
    pub async fn sync_policy(&self) -> Result<(), String> {
        let _guard = POLICY_LOCK.lock().await;
        let users = self.list_users().await?;
        let rooms: Vec<String> = users
            .into_iter()
            .map(|u| u.name)
            .filter(|n| n.starts_with(ROOM_USER_PREFIX))
            .collect();
        let policy = acl_policy(&rooms);
        self.request(reqwest::Method::PUT, "/api/v1/policy", Some(&json!({ "policy": policy })))
            .await
            .map(|_| ())
    }

    /// Nodes of one member (same hostname; Headscale bumps given_name on collisions).
    fn member_nodes(&self, nodes: &[HsNode], user_id: &str) -> Vec<HsNode> {
        let mut mine: Vec<HsNode> = nodes.iter().filter(|n| n.belongs_to(user_id)).cloned().collect();
        mine.sort_by(|a, b| rank(b).cmp(&rank(a)));
        mine
    }

    /// Delete every node of a member, plus the preauth keys? (keys expire on their own).
    async fn delete_member_nodes(&self, nodes: &[HsNode], user_id: &str) -> Result<(), String> {
        for node in self.member_nodes(nodes, user_id) {
            self.delete_node(&node.id).await?;
        }
        Ok(())
    }
}

trait SerdeInto: Sized {
    fn serde_into<T: DeserializeOwned>(self) -> Result<T, String>;
}

impl SerdeInto for Value {
    fn serde_into<T: DeserializeOwned>(self) -> Result<T, String> {
        serde_json::from_value(self).map_err(|e| format!("Headscale: unexpected response: {e}"))
    }
}

fn login_server_of(node: &Node) -> Result<String, String> {
    normalize_base(node.login_server.as_deref().unwrap_or_else(|| node.url.as_deref().unwrap_or("")))
}

#[async_trait]
impl NetworkProvider for HeadscaleProvider {
    fn kind(&self) -> ProviderType {
        ProviderType::Headscale
    }

    fn node(&self) -> &Node {
        &self.node
    }

    async fn create(&self, room_id: &str, _region_peers: Vec<String>) -> Result<NetworkHandle, String> {
        let name = format!("{ROOM_USER_PREFIX}{}", room_id.to_ascii_lowercase());
        let user = self.ensure_user(&name, &format!("e7 room {room_id}")).await?;
        self.sync_policy().await?;
        Ok(NetworkHandle {
            room_id: room_id.to_string(),
            node_id: self.node.id.clone(),
            provider: ProviderType::Headscale,
            network_name: name,
            // No shared secret in Headscale: members authenticate with per-join keys.
            network_secret: nanoid::nanoid!(32),
            subnet: None,
            provider_ref: Some(user.id),
            pool_cidr: None,
            peers: Vec::new(),
            assigned: Vec::new(),
            epoch: 0,
            rotated_at: None,
        })
    }

    async fn add_member(&self, net: &mut NetworkHandle, user_id: &str, _username: &str) -> Result<JoinBundle, String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let expiration = key_expiration();
        let auth_key = self.create_preauth_key(headscale_user, &expiration).await?;
        let hostname = member_hostname(user_id);
        Ok(JoinBundle {
            provider: ProviderType::Headscale,
            easytier: None,
            headscale: Some(HeadscaleJoin {
                login_server: self.login_server()?,
                auth_key,
                hostname,
            }),
            expires_at: Some(expiration),
        })
    }

    async fn remove_member(&self, net: &mut NetworkHandle, user_id: &str) -> Result<(), String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        self.delete_member_nodes(&nodes, user_id).await
    }

    async fn member_status(&self, net: &NetworkHandle, user_id: &str) -> Result<Option<MemberStatus>, String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        Ok(self.member_nodes(&nodes, user_id).first().map(|n| MemberStatus {
            online: n.online,
            virtual_ip: n.virtual_ip(),
            source: "server".into(),
        }))
    }

    async fn members_status(&self, net: &NetworkHandle, user_ids: &[String]) -> Result<Vec<(String, MemberStatus)>, String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        Ok(user_ids
            .iter()
            .filter_map(|user_id| {
                self.member_nodes(&nodes, user_id).first().map(|n| {
                    (
                        user_id.clone(),
                        MemberStatus { online: n.online, virtual_ip: n.virtual_ip(), source: "server".into() },
                    )
                })
            })
            .collect())
    }

    async fn prune_unknown(&self, net: &NetworkHandle, known_user_ids: &[String]) -> Result<(), String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        for node in &nodes {
            if !known_user_ids.iter().any(|user_id| node.belongs_to(user_id)) {
                log::info!("e7: headscale dropping unknown node {} ({}) in room {}", node.name, node.id, net.room_id);
                self.delete_node(&node.id).await?;
            }
        }
        Ok(())
    }

    /// Nothing shared to rotate: every node is dropped so each member has to
    /// fetch a fresh bundle (new key) and register again.
    async fn rotate_secret(&self, net: &mut NetworkHandle) -> Result<(), String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        for node in nodes {
            self.delete_node(&node.id).await?;
        }
        Ok(())
    }

    async fn delete(&self, net: NetworkHandle) -> Result<(), String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        // Headscale refuses to delete a user that still has nodes: drain first.
        for node in self.list_nodes(Some(headscale_user)).await? {
            self.delete_node(&node.id).await?;
        }
        self.delete_user(headscale_user).await?;
        self.sync_policy().await
    }

    async fn health(&self) -> NodeHealth {
        let started = Instant::now();
        match self.list_users().await {
            Ok(_) => NodeHealth {
                status: "ok".into(),
                latency_ms: Some(started.elapsed().as_millis() as u32),
                geo: None,
                checked_at: Some(crate::model::now()),
                error: None,
            },
            Err(error) => NodeHealth {
                status: "unreachable".into(),
                latency_ms: None,
                geo: None,
                checked_at: Some(crate::model::now()),
                error: Some(error),
            },
        }
    }

    async fn sync_policy(&self) -> Result<(), String> {
        HeadscaleProvider::sync_policy(self).await
    }

    /// Drop expired nodes and all but the newest node per member (a member that
    /// re-registered from a fresh tailscaled state leaves a stale twin behind).
    async fn reconcile(&self, net: &NetworkHandle) -> Result<(), String> {
        let headscale_user = net.provider_ref.as_deref().ok_or("房间尚未在 Headscale 创建")?;
        let nodes = self.list_nodes(Some(headscale_user)).await?;
        // Group by the hostname the client asked for: every twin shares it.
        let mut hosts: Vec<String> = nodes.iter().map(|n| n.requested_host().to_string()).collect();
        hosts.sort();
        hosts.dedup();
        for host in hosts {
            let mut twins: Vec<&HsNode> = nodes.iter().filter(|n| n.requested_host() == host).collect();
            twins.sort_by(|a, b| rank(b).cmp(&rank(a)));
            for stale in twins.iter().skip(1).chain(twins.first().filter(|n| expired(n))) {
                log::info!("e7: headscale pruning stale node {} ({})", stale.name, stale.id);
                self.delete_node(&stale.id).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn pure_helpers() {
        assert_eq!(normalize_base("http://Host:8080/").unwrap(), "http://Host:8080");
        assert!(normalize_base("headscale:8080").is_err(), "scheme required");
        assert!(normalize_base("ftp://x").is_err());
        assert_eq!(member_hostname("01M90YBCXDD6JT90XA0PMZ5RQV"), "e7-01m90ybcxdd6jt90xa0pmz5rqv");
        assert_eq!(member_hostname("a_b.c"), "e7-a-b-c");
        assert!(member_hostname(&"x".repeat(100)).len() <= 63);
        assert!(is_member_hostname("e7-u1", "U1"));
        assert!(is_member_hostname("e7-u1-1", "U1"), "collision suffix");
        assert!(!is_member_hostname("e7-u10", "U1"), "not a suffix");
        assert!(!is_member_hostname("e7-u1-x", "U1"));
        // Compared as parsed JSON: key order depends on serde_json features (preserve_order
        // gets unified in when this crate is tested together with revolt-e7).
        let policy: Value = serde_json::from_str(&acl_policy(&["e7-room-a".into(), "e7-room-b".into()])).unwrap();
        assert_eq!(
            policy,
            json!({"acls": [
                {"action": "accept", "src": ["e7-room-a@"], "dst": ["e7-room-a@:*"]},
                {"action": "accept", "src": ["e7-room-b@"], "dst": ["e7-room-b@:*"]}
            ]})
        );
        let expiry = iso8601_timestamp::Timestamp::parse(&key_expiration()).expect("rfc3339");
        assert!(std::time::SystemTime::from(expiry) > std::time::SystemTime::now());
    }

    fn node() -> Node {
        let mut node = Node::new_official(ProviderType::Headscale, "hs".into(), "cn".into());
        node.url = Some("http://127.0.0.1:1/".into());
        node.login_server = Some("http://10.0.2.2:18081/".into());
        node
    }

    #[test]
    fn login_server_defaults_to_api_url() {
        let mut n = node();
        n.login_server = None;
        let provider = HeadscaleProvider::new(n, "k".into()).unwrap();
        assert_eq!(provider.login_server().unwrap(), "http://127.0.0.1:1");
        assert_eq!(HeadscaleProvider::new(node(), "k".into()).unwrap().login_server().unwrap(), "http://10.0.2.2:18081");
        let mut broken = node();
        broken.login_server = Some("nope".into());
        assert!(HeadscaleProvider::new(broken, "k".into()).is_err());
        let mut nokey = node();
        nokey.secret = None;
        assert!(HeadscaleProvider::new(nokey, "  ".into()).is_err());
    }

    /// Tiny Headscale stand-in: routes by method + path, records every request.
    async fn serve() -> (String, Arc<std::sync::Mutex<Vec<(String, String, Option<String>, String)>>>) {
        let log: Arc<std::sync::Mutex<Vec<(String, String, Option<String>, String)>>> = Default::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { continue };
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 { break (String::new(), String::new()); }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..at]).to_string();
                            let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                            if buf.len() >= at + 4 + len { break (head, String::from_utf8_lossy(&buf[at + 4..at + 4 + len]).to_string()); }
                        }
                    };
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or_default().to_string();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let auth = head.lines().find_map(|l| l.strip_prefix("authorization: ").map(str::to_string));
                    seen.lock().unwrap().push((method.clone(), path.clone(), auth.clone(), body.clone()));
                    let key_ok = auth.as_deref() == Some("Bearer good");
                    let json_body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let (status, reply) = match (method.as_str(), path.as_str()) {
                        _ if !key_ok => ("401 Unauthorized", "Unauthorized".to_string()),
                        ("POST", "/api/v1/user") => ("200", json!({"user": {"id": "7", "name": json_body["name"], "createdAt": "2026-01-01T00:00:00Z"}}).to_string()),
                        ("GET", "/api/v1/user") => ("200", json!({"users": [{"id": "7", "name": "e7-room-01abc"}]}).to_string()),
                        ("DELETE", "/api/v1/user/7") => ("200", json!({"user": {"id": "7"}}).to_string()),
                        ("PUT", "/api/v1/policy") => ("200", json!({"policy": json_body["policy"], "updatedAt": "2026-01-01T00:00:00Z"}).to_string()),
                        ("POST", "/api/v1/preauthkey") => ("200", json!({"preAuthKey": {"user": {"id": json_body["user"], "name": "e7-room-01abc"}, "id": "9", "key": "hskey-auth-test", "reusable": json_body["reusable"], "ephemeral": json_body["ephemeral"], "used": false, "expiration": json_body["expiration"], "aclTags": []}}).to_string()),
                        ("GET", p) if p.starts_with("/api/v1/node?userId=") => ("200", json!({"nodes": [
                            {"id": "1", "name": "e7-u1", "givenName": "e7-u1", "user": {"id": "7", "name": "e7-room-01abc"}, "ipAddresses": ["100.64.0.1", "fd7a:115c:a1e0::1"], "online": true, "lastSeen": "2026-01-02T00:00:00Z", "createdAt": "2026-01-01T00:00:00Z", "expiry": null},
                            {"id": "2", "name": "e7-u1", "givenName": "e7-u1-1", "user": {"id": "7", "name": "e7-room-01abc"}, "ipAddresses": ["100.64.0.5"], "online": false, "lastSeen": "2026-01-01T00:00:00Z", "createdAt": "2026-01-03T00:00:00Z", "expiry": null}
                        ]}).to_string()),
                        ("DELETE", p) if p.starts_with("/api/v1/node/") => ("200", "{}".to_string()),
                        _ => ("404", json!({"code": 5, "message": "not found"}).to_string()),
                    };
                    let out = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                    let _ = socket.write_all(out.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), log)
    }

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    fn calls(log: &std::sync::Mutex<Vec<(String, String, Option<String>, String)>>, method: &str, path: &str) -> Vec<String> {
        log.lock().unwrap().iter().filter(|(m, p, _, _)| m == method && p.starts_with(path)).map(|(_, _, _, b)| b.clone()).collect()
    }

    #[tokio::test]
    async fn room_lifecycle_against_mock_api() {
        let (base, log) = serve().await;
        let mut n = node();
        n.url = Some(base.clone());
        let provider = HeadscaleProvider::new(n, "good".into()).unwrap();

        let mut net = provider.create("01ABC", vec![]).await.unwrap();
        assert_eq!(net.network_name, "e7-room-01abc");
        assert_eq!(net.provider_ref.as_deref(), Some("7"));
        let created: Value = serde_json::from_str(&calls(&log, "POST", "/api/v1/user")[0]).unwrap();
        assert_eq!(created, json!({"displayName": "e7 room 01ABC", "name": "e7-room-01abc"}));
        assert!(calls(&log, "PUT", "/api/v1/policy")[0].contains("e7-room-01abc@"), "isolation policy pushed");

        let bundle = provider.add_member(&mut net, "U1", "alice").await.unwrap();
        let join = bundle.headscale.unwrap();
        assert_eq!(bundle.provider, ProviderType::Headscale);
        assert!(bundle.easytier.is_none());
        assert_eq!(join.login_server, "http://10.0.2.2:18081", "clients get the login_server, not the api url");
        assert_eq!(join.auth_key, "hskey-auth-test");
        assert_eq!(join.hostname, "e7-u1");
        assert!(bundle.expires_at.is_some());
        let key_call = &calls(&log, "POST", "/api/v1/preauthkey")[0];
        assert!(key_call.contains(r#""user":"7""#) && key_call.contains(r#""reusable":false"#) && key_call.contains(r#""ephemeral":false"#), "{key_call}");

        let statuses = provider.members_status(&net, &["U1".into(), "U2".into()]).await.unwrap();
        assert_eq!(statuses.len(), 1, "U2 never registered");
        assert_eq!(statuses[0].1.virtual_ip.as_deref(), Some("100.64.0.1"), "online node wins over the stale twin");
        assert!(statuses[0].1.online);
        assert_eq!(provider.member_status(&net, "U1").await.unwrap().unwrap().source, "server");

        provider.reconcile(&net).await.unwrap();
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/2").len(), 1, "stale twin pruned");
        assert!(calls(&log, "DELETE", "/api/v1/node/1").is_empty(), "live node kept");

        // A kick must take every node the member registered, not only the newest one.
        provider.remove_member(&mut net, "U1").await.unwrap();
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/1").len(), 1, "live node of the kicked member deleted");
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/2").len(), 2, "twin of the kicked member deleted again (idempotent)");
        provider.prune_unknown(&net, &["U1".into()]).await.unwrap();
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/1").len(), 1, "a node of a known member is never pruned");
        provider.prune_unknown(&net, &["U2".into()]).await.unwrap();
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/1").len(), 2, "node no known member owns is dropped");

        provider.delete(net).await.unwrap();
        assert_eq!(calls(&log, "DELETE", "/api/v1/node/1").len(), 3, "nodes drained before the user (after the kick and the prune above)");
        assert_eq!(calls(&log, "DELETE", "/api/v1/user/7").len(), 1);
        assert_eq!(calls(&log, "PUT", "/api/v1/policy").len(), 2, "policy regenerated after delete");

        let bad = HeadscaleProvider::new(node_with(base), "wrong".into()).unwrap();
        let health = bad.health().await;
        assert_eq!(health.status, "unreachable");
        assert!(health.error.unwrap().contains("401"));
    }

    fn node_with(url: String) -> Node {
        let mut n = node();
        n.url = Some(url);
        n
    }
}
