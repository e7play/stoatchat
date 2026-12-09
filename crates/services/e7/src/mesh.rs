//! Mesh channels: a server channel doubles as a networking room.
//!
//! Enabled at channel creation (checkbox in the create-channel dialog); every
//! server member can start the sidecar while inside the channel.

use std::sync::Arc;

use mongodb::bson::doc;
use revolt_database::{AMQP, Database, User};
use revolt_rooms::easytier::EasyTierProvider;
use revolt_rooms::headscale::HeadscaleProvider;
use revolt_rooms::model::{hostname_for, now, JoinBundle, NetworkHandle, Node, ProviderType};
use revolt_rooms::pool::SubnetPool;
use revolt_rooms::provider::NetworkProvider;
use serde::{Deserialize, Serialize};

use crate::store::{Store, COL_MESH, COL_MESH_MEMBERS, COL_NETWORKS, COL_PROVIDERS};
use crate::systembot;

pub const STALE_AFTER_SECS: u64 = 90;

/// `banned_until` of a permanent ban (the field is only ever absent when there is no ban).
pub const BANNED_FOREVER: &str = "9999-12-31T23:59:59Z";

/// Errors of the client-facing calls that the client reacts to by type (`type` in the
/// HTTP error body, see revolt_result); anything else stays a message for the user.
#[derive(Debug)]
pub enum MeshError {
    /// No longer a member of the server (kicked / banned / left).
    NotServerMember,
    /// Taken off the network by a manager; joining again is allowed.
    Kicked,
    /// Banned from joining until `banned_until`.
    Banned,
    /// EasyTier secret changed: fetch a fresh bundle and re-join.
    Rotated,
    /// The channel's mesh is disabled or gone (channel deleted): disconnect.
    Unavailable,
    Other(String),
}

impl From<String> for MeshError {
    fn from(error: String) -> Self {
        MeshError::Other(error)
    }
}

impl From<&str> for MeshError {
    fn from(error: &str) -> Self {
        MeshError::Other(error.to_string())
    }
}

impl From<MeshError> for revolt_result::Error {
    fn from(error: MeshError) -> Self {
        match error {
            MeshError::NotServerMember => revolt_result::create_error!(NotServerMember),
            MeshError::Kicked => revolt_result::create_error!(MeshKicked),
            MeshError::Banned => revolt_result::create_error!(MeshBanned),
            MeshError::Rotated => revolt_result::create_error!(SecretRotated),
            MeshError::Unavailable => revolt_result::create_error!(MeshUnavailable),
            MeshError::Other(error) => revolt_result::create_error!(FailedValidation { error }),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshChannel {
    pub channel_id: String,
    pub server_id: String,
    pub provider: ProviderType,
    pub region: String,
    pub node_id: String,
    /// active | disabled
    pub status: String,
    pub created_by: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshMember {
    pub channel_id: String,
    pub user_id: String,
    /// joined | connecting | online | offline
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ip: Option<String>,
    /// JSON string: peers / latency reported by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_info: Option<String>,
    pub joined_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// Banned from (re-)joining until this instant (ISO 8601); set by a manager, None = not banned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banned_until: Option<String>,
    /// Secret epoch the member last fetched a bundle for (EasyTier): behind the network's = re-join.
    #[serde(default)]
    pub epoch: u32,
}

impl MeshMember {
    pub fn is_banned(&self) -> bool {
        in_future(self.banned_until.as_deref())
    }

    /// Has a live connection right now (heartbeat within STALE_AFTER_SECS).
    pub fn is_live(&self) -> bool {
        matches!(self.display_state(), "online" | "connecting")
    }

    /// State taking the heartbeat timeout (and a ban) into account.
    pub fn display_state(&self) -> &'static str {
        if self.is_banned() {
            return "banned";
        }
        if self.state == "online" || self.state == "connecting" {
            let stale = self
                .last_seen
                .as_deref()
                .and_then(parse_iso)
                .map(std::time::SystemTime::from)
                .map(|seen| seen.elapsed().map(|d| d.as_secs() > STALE_AFTER_SECS).unwrap_or(true))
                .unwrap_or(true);
            if stale {
                return "offline";
            }
        }
        match self.state.as_str() {
            "online" => "online",
            "connecting" => "connecting",
            "offline" => "offline",
            _ => "joined",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshMemberView {
    pub user_id: String,
    /// joined | connecting | online | offline | banned
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_info: Option<String>,
    /// While banned: when the ban ends (shown to managers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banned_until: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshInfo {
    pub channel_id: String,
    pub server_id: String,
    pub provider: ProviderType,
    pub region: String,
    /// active | disabled
    pub status: String,
    pub node: NodeSummary,
    pub members: Vec<MeshMemberView>,
    /// The caller's assigned address, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub my_ip: Option<String>,
    /// Safety notice the client must show before the user confirms joining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<Notice>,
    /// The caller may kick / ban members (server owner or e7 admin).
    #[serde(default)]
    pub can_manage: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: Vec<String>,
}

/// Safety notice the client must show before the user confirms joining.
pub fn safety_notice(provider: ProviderType) -> Notice {
    let mut body = vec![
        "组网会把你的电脑和此频道当前在线的成员放进同一个虚拟局域网，他们将能访问你电脑上开放的服务。".into(),
        "只在你信任的服务器里加入组网；恶意频道可能利用这一点扫描或攻击你的电脑。".into(),
        "Linux 用户：加入前请确认 22（SSH）端口没有对外暴露，或已用防火墙限制来源。".into(),
        "Windows 用户：加入前请确认 3389（远程桌面）端口已关闭或限制来源。".into(),
        "加入后可随时在频道顶部状态条断开组网。".into(),
    ];
    if provider == ProviderType::Headscale {
        body.push("此频道使用 Tailscale：需要电脑上已安装 Tailscale 客户端；加入会把 Tailscale 切换到本站的控制服务器，断开后如要回到原来的 Tailscale 网络需重新登录。".into());
        body.push("Tailscale 不转发局域网广播：靠「局域网游戏」自动发现房间的游戏，请改用成员列表里的 IP 直连。".into());
    }
    Notice { title: "加入组网前请确认".into(), body }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeSummary {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProviderType,
    pub region: String,
    pub community: bool,
    pub health: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HeartbeatPeer {
    pub user: String,
    /// direct | relay
    pub via: String,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub loss: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Heartbeat {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub virtual_ip: Option<String>,
    #[serde(default)]
    pub peers: Option<Vec<HeartbeatPeer>>,
}

// ---------------------------------------------------------------------------
// Provider registry (same as before, minus rooms)

fn pool_for(cidr: &str) -> Result<Arc<SubnetPool>, String> {
    SubnetPool::shared(cidr)
}

pub fn provider_for(node: &Node) -> Result<Box<dyn NetworkProvider>, String> {
    match node.kind {
        ProviderType::Easytier => {
            let cidr = node
                .subnet_pool
                .first()
                .cloned()
                .unwrap_or_else(|| "10.127.0.0/16".to_string());
            Ok(Box::new(EasyTierProvider::new(node.clone(), pool_for(&cidr)?)))
        }
        // Our own Headscale control plane; the api key is decrypted here, never stored plain.
        ProviderType::Headscale => {
            let secret = node
                .secret
                .as_deref()
                .ok_or("Headscale 节点没有 api key（用 /node add headscale 重新登记）")?;
            let api_key = crate::crypto::decrypt(secret).ok_or("Headscale api key 无法解密（E7_SECRET_KEY 变了？）")?;
            Ok(Box::new(HeadscaleProvider::new(node.clone(), api_key)?))
        }
    }
}

/// Does the control plane of this node answer with the stored key? (Headscale: one authenticated call.)
pub async fn probe_provider(node: &Node) -> Result<revolt_rooms::model::NodeHealth, String> {
    let provider = provider_for(node)?;
    Ok(provider.health().await)
}

pub async fn nodes_for_region(store: &Store, region: &str) -> Result<Vec<Node>, String> {
    let mut nodes: Vec<Node> = store
        .list(COL_PROVIDERS, doc! { "region": region, "status": "approved" })
        .await?;
    nodes.retain(|n| n.health.as_ref().map_or(true, |h| h.status != "unreachable"));
    nodes.sort_by_key(|n| (!n.is_default, n.community));
    Ok(nodes)
}

pub fn region_peers(nodes: &[Node]) -> Vec<String> {
    let mut peers: Vec<String> = Vec::new();
    for node in nodes.iter().take(6) {
        for peer in &node.peers {
            if !peers.contains(peer) && peers.len() < 4 {
                peers.push(peer.clone());
            }
        }
    }
    peers
}

// ---------------------------------------------------------------------------
// Service

pub struct Mesh<'a> {
    pub store: &'a Store,
    pub db: &'a Database,
}

fn member_key(channel_id: &str, user_id: &str) -> String {
    format!("{channel_id}:{user_id}")
}

fn parse_iso(value: &str) -> Option<std::time::SystemTime> {
    iso8601_timestamp::Timestamp::parse(value).map(|ts| std::time::SystemTime::from(ts))
}

/// Is the ISO instant still ahead of us (None / unparsable = no)?
fn in_future(value: Option<&str>) -> bool {
    value
        .and_then(parse_iso)
        .map(|at| at > std::time::SystemTime::now())
        .unwrap_or(false)
}

/// Now + `secs`, ISO 8601.
fn in_secs(secs: u64) -> String {
    iso8601_timestamp::Timestamp::now_utc()
        .checked_add(iso8601_timestamp::Duration::seconds(secs as i64))
        .unwrap_or_else(iso8601_timestamp::Timestamp::now_utc)
        .format()
        .to_string()
}

/// "2026-12-09T05:16:02.123Z" -> "2026-12-09 05:16 UTC" for messages to people.
fn pretty_time(value: &str) -> String {
    match parse_iso(value) {
        Some(_) if value.len() >= 16 => format!("{} {} UTC", &value[..10], &value[11..16]),
        _ => value.to_string(),
    }
}

/// Seconds since an ISO instant (None = never, reported as u64::MAX so it counts as overdue).
fn secs_since(value: Option<&str>) -> u64 {
    value
        .and_then(parse_iso)
        .and_then(|at| at.elapsed().ok())
        .map(|d| d.as_secs())
        .unwrap_or(u64::MAX)
}

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

impl<'a> Mesh<'a> {
    async fn server_of(&self, channel_id: &str) -> Result<(revolt_database::Channel, String), String> {
        let channel = self
            .db
            .fetch_channel(channel_id)
            .await
            .map_err(|_| "频道不存在".to_string())?;
        let server = match &channel {
            revolt_database::Channel::TextChannel { server, .. } => server.clone(),
            _ => return Err("只有服务器频道能开启组网".into()),
        };
        Ok((channel, server))
    }

    async fn require_server_member(&self, user: &User, server: &str) -> Result<(), String> {
        self.db
            .fetch_member(server, &user.id)
            .await
            .map(|_| ())
            .map_err(|_| "只有服务器成员能使用组网".into())
    }

    async fn can_manage(&self, user: &User, server_id: &str) -> Result<bool, String> {
        if crate::commands::is_admin(&user.id) {
            return Ok(true);
        }
        let server = self
            .db
            .fetch_server(server_id)
            .await
            .map_err(|_| "服务器不存在".to_string())?;
        Ok(server.owner == user.id)
    }

    /// Enable mesh on a channel (called with ManageChannel already verified at creation).
    pub async fn enable(
        &self,
        user: &User,
        server_id: &str,
        channel_id: &str,
        provider_want: ProviderType,
        region: String,
        node_id: Option<String>,
    ) -> Result<MeshInfo, String> {
        if !matches!(region.as_str(), "cn" | "intl") {
            return Err("region 只能是 cn 或 intl".into());
        }
        let nodes = nodes_for_region(self.store, &region).await?;
        let node = match node_id {
            Some(id) => {
                let node: Node = self
                    .store
                    .get(COL_PROVIDERS, &id)
                    .await?
                    .ok_or_else(|| "所选节点不存在".to_string())?;
                if node.status != revolt_rooms::model::NodeStatus::Approved {
                    return Err("所选节点未上线".into());
                }
                if node.region != region {
                    return Err("所选节点与区域不一致".into());
                }
                node
            }
            None => nodes
                .first()
                .ok_or_else(|| format!("区域 {region} 还没有可用节点，管理员需先 /node add"))?
                .clone(),
        };
        if node.kind != provider_want {
            return Err(format!(
                "所选节点是 {}，与选择的后端不一致",
                match node.kind {
                    ProviderType::Easytier => "EasyTier",
                    ProviderType::Headscale => "Headscale",
                }
            ));
        }
        let provider = provider_for(&node)?;
        // Re-configuring a channel that already has a network (node / provider / region changed,
        // saved from the channel settings): retire the old one first, otherwise its control-plane
        // objects (Headscale user + ACL entry) or EasyTier subnet stay behind.
        if self.store.get::<MeshChannel>(COL_MESH, channel_id).await?.is_some() {
            self.teardown(channel_id).await?;
        }
        let network = provider.create(channel_id, region_peers(&nodes)).await?;
        let mesh = MeshChannel {
            channel_id: channel_id.to_string(),
            server_id: server_id.to_string(),
            provider: provider_want,
            region: region.clone(),
            node_id: node.id.clone(),
            status: "active".into(),
            created_by: user.id.clone(),
            created_at: now(),
        };
        self.store.put(COL_MESH, channel_id, &mesh).await?;
        self.store.put(COL_NETWORKS, channel_id, &network).await?;
        self.info(user, channel_id).await
    }

    pub async fn disable(&self, user: &User, channel_id: &str) -> Result<(), String> {
        let mesh = self.active(channel_id).await?;
        if !self.can_manage(user, &mesh.server_id).await? {
            return Err("只有服务器所有者能关闭组网".into());
        }
        self.teardown(channel_id).await
    }

    /// End the channel's network for everyone: control plane, member records, our records.
    /// Also used when the channel or its server is deleted (no permission check there).
    pub async fn teardown(&self, channel_id: &str) -> Result<(), String> {
        let mesh = self.active(channel_id).await?;
        // A retired node must not leave the channel stuck: drop our records even when the
        // control plane can no longer be reached (its leftovers are cleaned up by /node retire).
        let node = match self.node(&mesh).await {
            Ok(node) => Some(node),
            Err(error) => {
                log::warn!("e7: disabling mesh {channel_id} without its node: {error}");
                None
            }
        };
        if let Some(node) = node {
            let provider = provider_for(&node)?;
            if let Ok(network) = self.network(channel_id).await {
                provider.delete(network).await?;
            }
        }
        for member in self.members(channel_id).await? {
            self.store
                .delete(COL_MESH_MEMBERS, &member_key(channel_id, &member.user_id))
                .await?;
        }
        self.store.delete(COL_MESH, channel_id).await?;
        self.store.delete(COL_NETWORKS, channel_id).await?;
        Ok(())
    }

    /// Join bundle for the caller; assigns a free address on first use.
    pub async fn join_bundle(&self, user: &User, channel_id: &str, confirmed: bool) -> Result<JoinBundle, MeshError> {
        if !confirmed {
            return Err("加入组网前需要在频道顶部确认（已阅读安全提示）".into());
        }
        let mesh = self.active(channel_id).await?;
        if self.require_server_member(user, &mesh.server_id).await.is_err() {
            return Err(MeshError::NotServerMember);
        }
        let key = member_key(channel_id, &user.id);
        let existing: Option<MeshMember> = self.store.get(COL_MESH_MEMBERS, &key).await?;
        if existing.as_ref().is_some_and(|m| m.is_banned()) {
            return Err(MeshError::Banned);
        }
        let node = self.node(&mesh).await?;
        let provider = provider_for(&node)?;
        let mut network = self.network(channel_id).await?;
        let bundle = provider
            .add_member(&mut network, &user.id, &user.username)
            .await?;
        let ip = bundle
            .easytier
            .as_ref()
            .and_then(|j| j.ipv4.as_deref())
            .map(|ip| ip.split('/').next().unwrap_or(ip).to_string());
        let member = match existing {
            // Re-joining (after a kick, or once a ban ran out) starts from a clean record at
            // the network's current secret epoch.
            Some(mut member) => {
                member.epoch = network.epoch;
                member.banned_until = None;
                member
            }
            None => MeshMember {
                channel_id: channel_id.to_string(),
                user_id: user.id.clone(),
                state: "joined".into(),
                virtual_ip: ip,
                peer_info: None,
                joined_at: now(),
                last_seen: None,
                banned_until: None,
                epoch: network.epoch,
            },
        };
        self.store.put(COL_MESH_MEMBERS, &key, &member).await?;
        self.store.put(COL_NETWORKS, channel_id, &network).await?;
        Ok(bundle)
    }

    /// Client heartbeat. Besides bookkeeping this is where the server enforces the
    /// member's standing (the safety net behind the kick / ban / leave hooks): someone
    /// who is gone from the server is taken off the network right here, and the typed
    /// error tells the client to disconnect or re-join.
    pub async fn heartbeat(&self, user: &User, channel_id: &str, beat: Heartbeat) -> Result<(), MeshError> {
        let mesh = self
            .active(channel_id)
            .await
            .map_err(|_| MeshError::Unavailable)?;
        if self.require_server_member(user, &mesh.server_id).await.is_err() {
            let live = self
                .store
                .get::<MeshMember>(COL_MESH_MEMBERS, &member_key(channel_id, &user.id))
                .await
                .ok()
                .flatten()
                .is_some_and(|m| m.is_live());
            if let Err(error) = self.detach(&mesh, &user.id, live && mesh.provider == ProviderType::Easytier).await {
                log::warn!("e7: detaching {} from {}: {error}", user.id, channel_id);
            }
            return Err(MeshError::NotServerMember);
        }
        let key = member_key(channel_id, &user.id);
        let Some(mut member) = self
            .store
            .get::<MeshMember>(COL_MESH_MEMBERS, &key)
            .await?
        else {
            return Err(MeshError::Kicked);
        };
        if member.is_banned() {
            return Err(MeshError::Banned);
        }
        if member.epoch != self.network(channel_id).await?.epoch {
            return Err(MeshError::Rotated);
        }
        if let Some(state) = beat.state {
            if !matches!(state.as_str(), "joined" | "connecting" | "online" | "offline") {
                return Err("invalid state".into());
            }
            member.state = state;
        }
        if beat.virtual_ip.is_some() {
            member.virtual_ip = beat.virtual_ip;
        }
        if let Some(peers) = beat.peers {
            member.peer_info = Some(serde_json::to_string(&peers).map_err(|e| e.to_string())?);
        }
        if member.state == "online" || member.state == "connecting" {
            member.last_seen = Some(now());
        } else {
            member.last_seen = None;
        }
        self.store.put(COL_MESH_MEMBERS, &key, &member).await?;
        Ok(())
    }

    /// Take one member off the network: control plane, assigned address, member record.
    ///
    /// `rotate` issues a new EasyTier secret. EasyTier has no per-member credential, so
    /// it is the only way to cut a live connection (or to stop a credential the member
    /// already holds from working); everyone else re-joins on their next heartbeat.
    /// Headscale drops the member's nodes and, as those are mapped back by hostname,
    /// whatever else in the room no remaining member owns.
    async fn detach(&self, mesh: &MeshChannel, user_id: &str, rotate: bool) -> Result<(), String> {
        match self.node(mesh).await {
            Ok(node) => {
                let provider = provider_for(&node)?;
                let mut network = self.network(&mesh.channel_id).await?;
                provider.remove_member(&mut network, user_id).await?;
                if rotate {
                    provider.rotate_secret(&mut network).await?;
                }
                if mesh.provider == ProviderType::Headscale {
                    let known: Vec<String> = self
                        .members(&mesh.channel_id)
                        .await?
                        .into_iter()
                        .filter(|m| m.user_id != user_id)
                        .map(|m| m.user_id)
                        .collect();
                    if let Err(error) = provider.prune_unknown(&network, &known).await {
                        log::warn!("e7: pruning unknown nodes of {}: {error}", mesh.channel_id);
                    }
                }
                self.store.put(COL_NETWORKS, &mesh.channel_id, &network).await?;
            }
            // A retired node must not leave the member stuck: drop our record regardless.
            Err(error) => log::warn!("e7: detaching {user_id} from {} without its node: {error}", mesh.channel_id),
        }
        self.store
            .delete(COL_MESH_MEMBERS, &member_key(&mesh.channel_id, user_id))
            .await?;
        Ok(())
    }

    async fn require_manager(&self, user: &User, channel_id: &str) -> Result<MeshChannel, String> {
        let mesh = self.active(channel_id).await?;
        if !self.can_manage(user, &mesh.server_id).await? {
            return Err("只有服务器所有者能管理组网成员".into());
        }
        Ok(mesh)
    }

    /// "#name" of a channel for messages.
    async fn channel_label(&self, channel_id: &str) -> String {
        match self.db.fetch_channel(channel_id).await {
            Ok(revolt_database::Channel::TextChannel { name, .. }) => format!("#{name}"),
            _ => "#频道".to_string(),
        }
    }

    /// Kick a member off the channel's network (owner / e7 admin). They may join again.
    pub async fn kick(&self, amqp: &AMQP, user: &User, channel_id: &str, target: &str) -> Result<MeshInfo, String> {
        let mesh = self.require_manager(user, channel_id).await?;
        if target == user.id {
            return Err("不能踢自己；要离开请用「断开组网」".into());
        }
        let member = self
            .store
            .get::<MeshMember>(COL_MESH_MEMBERS, &member_key(channel_id, target))
            .await?;
        // Cutting a connection costs everyone a re-join on EasyTier: only pay it when there is one.
        let rotate = mesh.provider == ProviderType::Easytier && member.as_ref().is_some_and(|m| m.is_live());
        self.detach(&mesh, target, rotate).await?;
        push_membership_ended(target, channel_id, false).await;
        if rotate {
            push_network_reset(self.store, channel_id, Some(target)).await;
        }
        let label = self.channel_label(channel_id).await;
        systembot::notify(&self.db, amqp, target, format!("你已被管理员移出 {label} 的组网，可以重新加入。")).await;
        log::info!("e7: {} kicked {} from {} (rotate={rotate})", user.id, target, channel_id);
        self.info(user, channel_id).await
    }

    /// Ban a member from the channel's network for `minutes` (None / 0 = permanent).
    /// Always rotates on EasyTier: the secret is already in their hands.
    pub async fn ban(
        &self,
        amqp: &AMQP,
        user: &User,
        channel_id: &str,
        target: &str,
        minutes: Option<u64>,
    ) -> Result<MeshInfo, String> {
        let mesh = self.require_manager(user, channel_id).await?;
        if target == user.id {
            return Err("不能禁止自己".into());
        }
        let banned_until = match minutes {
            Some(minutes) if minutes > 0 => in_secs(minutes * 60),
            _ => BANNED_FOREVER.to_string(),
        };
        self.detach(&mesh, target, mesh.provider == ProviderType::Easytier).await?;
        push_membership_ended(target, channel_id, true).await;
        if mesh.provider == ProviderType::Easytier {
            push_network_reset(self.store, channel_id, Some(target)).await;
        }
        // The record stays (state banned) so the ban can be seen and lifted; join_bundle refuses it.
        let key = member_key(channel_id, target);
        let mut member: MeshMember = self.store.get(COL_MESH_MEMBERS, &key).await?.unwrap_or(MeshMember {
            channel_id: channel_id.to_string(),
            user_id: target.to_string(),
            state: "offline".into(),
            virtual_ip: None,
            peer_info: None,
            joined_at: now(),
            last_seen: None,
            banned_until: None,
            epoch: 0,
        });
        member.state = "offline".into();
        member.virtual_ip = None;
        member.last_seen = None;
        member.banned_until = Some(banned_until.clone());
        self.store.put(COL_MESH_MEMBERS, &key, &member).await?;
        let label = self.channel_label(channel_id).await;
        let until = if banned_until == BANNED_FOREVER {
            "永久".to_string()
        } else {
            pretty_time(&banned_until)
        };
        systembot::notify(&self.db, amqp, target, format!("你已被管理员禁止加入 {label} 的组网（至 {until}）。")).await;
        log::info!("e7: {} banned {} from {} until {:?}", user.id, target, channel_id, banned_until);
        self.info(user, channel_id).await
    }

    /// Lift a ban: the member may join again (their record is dropped).
    pub async fn unban(&self, amqp: &AMQP, user: &User, channel_id: &str, target: &str) -> Result<MeshInfo, String> {
        self.require_manager(user, channel_id).await?;
        let key = member_key(channel_id, target);
        let member: Option<MeshMember> = self.store.get(COL_MESH_MEMBERS, &key).await?;
        if member.as_ref().is_some_and(|m| m.banned_until.is_some()) {
            self.store.delete(COL_MESH_MEMBERS, &key).await?;
            let label = self.channel_label(channel_id).await;
            systembot::notify(&self.db, amqp, target, format!("你已可以重新加入 {label} 的组网。")).await;
            log::info!("e7: {} unbanned {} from {}", user.id, target, channel_id);
        }
        self.info(user, channel_id).await
    }

    /// Let a member pick a free host address inside the channel's /24.
    pub async fn set_my_ip(&self, user: &User, channel_id: &str, ip: &str) -> Result<MeshInfo, String> {
        let mesh = self.active(channel_id).await?;
        self.require_server_member(user, &mesh.server_id).await?;
        let mut network = self.network(channel_id).await?;
        let key = member_key(channel_id, &user.id);
        let mut member: MeshMember = self
            .store
            .get(COL_MESH_MEMBERS, &key)
            .await?
            .ok_or_else(|| "还没有拉取过入网参数".to_string())?;
        let subnet = network.subnet.as_deref().ok_or("这个频道没有固定网段")?;
        let prefix = subnet.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_default();
        let host = ip.trim().trim_end_matches("/24");
        let octets: Vec<u32> = host.split('.').filter_map(|o| o.parse::<u32>().ok()).collect();
        if octets.len() != 4 || !host.starts_with(&prefix) {
            return Err(format!("IP 必须在频道网段 {prefix}.0/24 内"));
        }
        let last = octets[3];
        if !(2..=254).contains(&last) {
            return Err("主机位必须在 2–254 之间".to_string());
        }
        if network
            .assigned
            .iter()
            .any(|(u, i)| u != &user.id && i.as_str() == host)
        {
            return Err(format!("{host} 已被其他成员占用"));
        }
        network.assigned.retain(|(u, _)| u != &user.id);
        network.assigned.push((user.id.clone(), host.to_string()));
        member.virtual_ip = Some(host.to_string());
        self.store.put(COL_NETWORKS, channel_id, &network).await?;
        self.store.put(COL_MESH_MEMBERS, &key, &member).await?;
        self.info(user, channel_id).await
    }

    /// UI info for a channel that may not have mesh enabled yet (200 + disabled instead of 400).
    pub async fn info_or_disabled(&self, user: &User, channel_id: &str) -> Result<MeshInfo, String> {
        let (channel, server) = self.server_of(channel_id).await?;
        self.require_server_member(user, &server).await?;
        match self.store.get::<MeshChannel>(COL_MESH, channel_id).await? {
            Some(_) => self.info(user, channel_id).await,
            None => {
                // Owner / e7 admin even before the first enable, so the UI can offer the button
                // from this response alone.
                let can_manage = self.can_manage(user, &server).await.unwrap_or(false);
                Ok(MeshInfo {
                    channel_id: channel_id.to_string(),
                    server_id: server,
                    provider: ProviderType::Easytier,
                    region: std::env::var("E7_DEFAULT_REGION").unwrap_or_else(|_| "cn".into()),
                    status: "disabled".into(),
                    node: NodeSummary {
                        id: String::new(),
                        name: String::new(),
                        kind: ProviderType::Easytier,
                        region: String::new(),
                        community: false,
                        health: "unknown".into(),
                    },
                    members: Vec::new(),
                    my_ip: None,
                    notice: None,
                    can_manage,
                })
            }
        }
    }

    /// UI info; any server member may look.
    pub async fn info(&self, user: &User, channel_id: &str) -> Result<MeshInfo, String> {
        let mesh = self.active(channel_id).await?;
        self.require_server_member(user, &mesh.server_id).await?;
        let can_manage = self.can_manage(user, &mesh.server_id).await.unwrap_or(false);
        let node = self.node(&mesh).await.ok();
        let mut members: Vec<MeshMemberView> = self
            .members(channel_id)
            .await?
            .iter()
            .map(|m| MeshMemberView {
                user_id: m.user_id.clone(),
                state: m.display_state().to_string(),
                virtual_ip: m.virtual_ip.clone(),
                peer_info: m.peer_info.clone(),
                banned_until: if m.is_banned() { m.banned_until.clone() } else { None },
            })
            .collect();
        members.sort_by(|a, b| a.user_id.cmp(&b.user_id));
        // Headscale knows who is really registered / online: merge its view over the heartbeats
        // (a member whose app crashed without a last heartbeat still shows the control plane's state).
        if let Some(node) = node.as_ref().filter(|n| n.kind == ProviderType::Headscale) {
            if let Err(error) = self.merge_server_status(node, channel_id, &mut members).await {
                log::warn!("e7: headscale member status for {channel_id}: {error}");
            }
        }
        // Banned members are off the network: only managers (who may lift the ban) see them.
        if !can_manage {
            members.retain(|m| m.state != "banned");
        }
        Ok(MeshInfo {
            channel_id: mesh.channel_id.clone(),
            server_id: mesh.server_id.clone(),
            provider: mesh.provider,
            region: mesh.region.clone(),
            status: mesh.status.clone(),
            node: NodeSummary {
                id: node.as_ref().map(|n| n.id.clone()).unwrap_or_default(),
                name: node.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
                kind: node.as_ref().map(|n| n.kind).unwrap_or(ProviderType::Easytier),
                region: node.as_ref().map(|n| n.region.clone()).unwrap_or_default(),
                community: node.as_ref().map(|n| n.community).unwrap_or(false),
                health: node
                    .as_ref()
                    .and_then(|n| n.health.as_ref().map(|h| h.status.clone()))
                    .unwrap_or_else(|| "unknown".into()),
            },
            my_ip: members
                .iter()
                .find(|m| m.user_id == user.id)
                .and_then(|m| m.virtual_ip.clone()),
            notice: Some(safety_notice(mesh.provider)),
            can_manage,
            members,
        })
    }

    /// Overlays the control plane's view (online + assigned address) onto the member list.
    async fn merge_server_status(
        &self,
        node: &Node,
        channel_id: &str,
        members: &mut [MeshMemberView],
    ) -> Result<(), String> {
        if members.is_empty() {
            return Ok(());
        }
        let network = self.network(channel_id).await?;
        let provider = provider_for(node)?;
        let ids: Vec<String> = members.iter().map(|m| m.user_id.clone()).collect();
        for (user_id, status) in provider.members_status(&network, &ids).await? {
            if let Some(member) = members.iter_mut().find(|m| m.user_id == user_id) {
                member.state = if status.online { "online" } else { "offline" }.to_string();
                if status.virtual_ip.is_some() {
                    member.virtual_ip = status.virtual_ip;
                }
            }
        }
        Ok(())
    }

    // -- helpers --------------------------------------------------------

    async fn active(&self, channel_id: &str) -> Result<MeshChannel, String> {
        let mesh: MeshChannel = self
            .store
            .get(COL_MESH, channel_id)
            .await?
            .ok_or_else(|| "这个频道没有开启组网".to_string())?;
        if mesh.status != "active" {
            return Err("这个频道的组网已停用".into());
        }
        Ok(mesh)
    }

    async fn node(&self, mesh: &MeshChannel) -> Result<Node, String> {
        self.store
            .get(COL_PROVIDERS, &mesh.node_id)
            .await?
            .ok_or_else(|| "组网所用节点已被删除".into())
    }

    async fn network(&self, channel_id: &str) -> Result<NetworkHandle, String> {
        self.store
            .get(COL_NETWORKS, channel_id)
            .await?
            .ok_or_else(|| "频道网络不存在".into())
    }

    async fn members(&self, channel_id: &str) -> Result<Vec<MeshMember>, String> {
        self.store
            .list(COL_MESH_MEMBERS, doc! { "channel_id": channel_id })
            .await
    }
}

// ---------------------------------------------------------------------------
// Push events (bonfire): the client reacts at once instead of on its next heartbeat

/// Tell one user their mesh session on a channel is over (kicked / banned / left the server).
async fn push_membership_ended(user_id: &str, channel_id: &str, banned: bool) {
    revolt_database::events::client::EventV1::MeshMembershipEnded {
        channel: channel_id.to_string(),
        banned,
    }
    .p(user_id.to_string())
    .await;
}

/// Tell the channel's members the secret changed: re-join now. `except` = the member that
/// caused it (they are not re-joining).
async fn push_network_reset(store: &Store, channel_id: &str, except: Option<&str>) {
    let Ok(members) = store
        .list::<MeshMember>(COL_MESH_MEMBERS, doc! { "channel_id": channel_id })
        .await
    else {
        return;
    };
    for user_id in members.into_iter().map(|m| m.user_id) {
        if Some(user_id.as_str()) == except {
            continue;
        }
        revolt_database::events::client::EventV1::MeshNetworkReset {
            channel: channel_id.to_string(),
        }
        .p(user_id)
        .await;
    }
}

// ---------------------------------------------------------------------------
// Hooks called by upstream routes (kick / ban / leave / delete) and the health loop

/// A user left, was kicked or was banned from a server: take them off every mesh channel
/// of it. Best-effort — never fails the caller's operation.
pub async fn member_removed(db: &Database, amqp: &AMQP, server_id: &str, user_id: &str) {
    let Some(store) = Store::new(db) else { return };
    let service = Mesh { store: &store, db };
    let channels: Vec<MeshChannel> = match store.list(COL_MESH, doc! { "server_id": server_id, "status": "active" }).await {
        Ok(channels) => channels,
        Err(error) => return log::warn!("e7: member_removed: listing meshes of {server_id}: {error}"),
    };
    for mesh in channels {
        let key = member_key(&mesh.channel_id, user_id);
        let Ok(Some(member)) = store.get::<MeshMember>(COL_MESH_MEMBERS, &key).await else { continue };
        let live = member.is_live();
        // Only a live connection is worth the re-join the rotation costs everyone else.
        let rotate = live && mesh.provider == ProviderType::Easytier;
        if let Err(error) = service.detach(&mesh, user_id, rotate).await {
            log::warn!("e7: member_removed {}: {error}", mesh.channel_id);
        }
        push_membership_ended(user_id, &mesh.channel_id, false).await;
        if rotate {
            push_network_reset(&store, &mesh.channel_id, Some(user_id)).await;
        }
        if live {
            let server = db.fetch_server(server_id).await.map(|s| s.name).unwrap_or_else(|_| "服务器".to_string());
            let label = service.channel_label(&mesh.channel_id).await;
            systembot::notify(db, amqp, user_id, format!("你已不在「{server}」，已断开 {label} 的组网。")).await;
        }
    }
}

/// A channel that had mesh on it was deleted: end its network (nobody can re-join).
pub async fn channel_deleted(db: &Database, channel_id: &str) {
    let Some(store) = Store::new(db) else { return };
    let service = Mesh { store: &store, db };
    if let Err(error) = service.teardown(channel_id).await {
        if !error.contains("没有开启组网") {
            log::warn!("e7: channel_deleted {channel_id}: {error}");
        }
    }
}

/// A server was deleted: end the network of every mesh channel in it.
pub async fn server_deleted(db: &Database, server_id: &str) {
    let Some(store) = Store::new(db) else { return };
    let service = Mesh { store: &store, db };
    let channels: Vec<MeshChannel> = store.list(COL_MESH, doc! { "server_id": server_id }).await.unwrap_or_default();
    for mesh in channels {
        if let Err(error) = service.teardown(&mesh.channel_id).await {
            log::warn!("e7: server_deleted {}: {error}", mesh.channel_id);
        }
    }
}

/// Default interval between EasyTier secret rotations; 0 disables the scheduled rotation.
pub const DEFAULT_ROTATE_SECS: u64 = 6 * 3600;
/// A room that never empties is rotated anyway after this long (bounds how long a leaked secret works).
pub const DEFAULT_ROTATE_MAX_SECS: u64 = 24 * 3600;

/// Housekeeping for every active mesh (health loop). One broken room never stops the rest.
/// - Members whose user is no longer in the server are taken off the network (covers a
///   hook that never ran and the user's own client going silent).
/// - Headscale: ACL re-sync per node, stale twins / expired nodes, nodes nobody owns.
/// - EasyTier: the scheduled secret rotation. Due after E7_ET_ROTATE_SECS, but only while
///   nobody is online (re-joining costs the others a short interruption); forced after
///   E7_ET_ROTATE_MAX_SECS so a room that never empties still rotates.
pub async fn housekeeping(store: &Store, db: &Database) -> Result<(), String> {
    let rotate_after = env_secs("E7_ET_ROTATE_SECS", DEFAULT_ROTATE_SECS);
    let rotate_force = env_secs("E7_ET_ROTATE_MAX_SECS", DEFAULT_ROTATE_MAX_SECS);
    let meshes: Vec<MeshChannel> = store.list(COL_MESH, doc! { "status": "active" }).await?;
    let service = Mesh { store, db };
    let mut synced: Vec<String> = Vec::new();
    for mesh in meshes {
        let result: Result<(), String> = async {
            let node: Node = store
                .get(COL_PROVIDERS, &mesh.node_id)
                .await?
                .ok_or_else(|| format!("node {} missing", mesh.node_id))?;
            let provider = provider_for(&node)?;
            let mut network: NetworkHandle = store
                .get(COL_NETWORKS, &mesh.channel_id)
                .await?
                .ok_or_else(|| "network record missing".to_string())?;

            for member in service.members(&mesh.channel_id).await? {
                if db.fetch_member(&mesh.server_id, &member.user_id).await.is_err() {
                    log::info!("e7: {} is not in server {} any more, detaching from {}", member.user_id, mesh.server_id, mesh.channel_id);
                    service.detach(&mesh, &member.user_id, member.is_live() && mesh.provider == ProviderType::Easytier).await?;
                }
            }

            match node.kind {
                ProviderType::Headscale => {
                    if !synced.contains(&node.id) {
                        provider.sync_policy().await?;
                        synced.push(node.id.clone());
                    }
                    provider.reconcile(&network).await?;
                    // Banned members' hostnames do not count as known: a node of theirs is a leaked key at work.
                    let known: Vec<String> = service.members(&mesh.channel_id).await?.into_iter().filter(|m| !m.is_banned()).map(|m| m.user_id).collect();
                    provider.prune_unknown(&network, &known).await?;
                }
                ProviderType::Easytier => {
                    if rotate_after == 0 {
                        return Ok(());
                    }
                    let since = secs_since(network.rotated_at.as_deref().or(Some(mesh.created_at.as_str())));
                    if since < rotate_after {
                        return Ok(());
                    }
                    // Only people count: a service (headless bot, e.g. a game server) is online
                    // 24/7 and re-joins on its own, so it must not keep the rotation waiting.
                    let mut online = 0;
                    for member in service.members(&mesh.channel_id).await?.iter().filter(|m| m.is_live()) {
                        let is_bot = db.fetch_user(&member.user_id).await.map(|u| u.bot.is_some()).unwrap_or(false);
                        if !is_bot {
                            online += 1;
                        }
                    }
                    if online > 0 && since < rotate_force {
                        log::info!("e7: rotation of {} deferred, {online} member(s) online", mesh.channel_id);
                        return Ok(());
                    }
                    provider.rotate_secret(&mut network).await?;
                    store.put(COL_NETWORKS, &mesh.channel_id, &network).await?;
                    log::info!("e7: rotated the EasyTier secret of {} (online members: {online})", mesh.channel_id);
                    push_network_reset(store, &mesh.channel_id, None).await;
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            log::warn!("e7: mesh housekeeping {}: {error}", mesh.channel_id);
        }
    }
    Ok(())
}

/// Approved nodes for the picker (all regions).
pub async fn list_nodes(store: &Store) -> Result<Vec<NodeSummary>, String> {
    let mut nodes: Vec<Node> = store
        .list(COL_PROVIDERS, doc! { "status": "approved" })
        .await?;
    nodes.retain(|n| n.health.as_ref().map_or(true, |h| h.status != "unreachable"));
    nodes.sort_by_key(|n| (n.region.clone(), !n.is_default, n.community));
    Ok(nodes
        .into_iter()
        .map(|n| NodeSummary {
            id: n.id,
            name: n.name,
            kind: n.kind,
            region: n.region,
            community: n.community,
            health: n.health.and_then(|h| Some(h.status)).unwrap_or_else(|| "unknown".into()),
        })
        .collect())
}

pub fn hostname(username: &str) -> String {
    hostname_for(username)
}
