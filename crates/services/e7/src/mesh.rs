//! Mesh channels: a server channel doubles as a networking room.
//!
//! Enabled at channel creation (checkbox in the create-channel dialog); every
//! server member can start the sidecar while inside the channel.

use std::sync::Arc;

use mongodb::bson::doc;
use revolt_database::{Database, User};
use revolt_rooms::easytier::EasyTierProvider;
use revolt_rooms::headscale::HeadscaleProvider;
use revolt_rooms::model::{hostname_for, now, JoinBundle, NetworkHandle, Node, ProviderType};
use revolt_rooms::pool::SubnetPool;
use revolt_rooms::provider::NetworkProvider;
use serde::{Deserialize, Serialize};

use crate::store::{Store, COL_MESH, COL_MESH_MEMBERS, COL_NETWORKS, COL_PROVIDERS};

pub const STALE_AFTER_SECS: u64 = 90;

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
}

impl MeshMember {
    /// State taking the heartbeat timeout into account.
    pub fn display_state(&self) -> &'static str {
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
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_info: Option<String>,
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
    pub async fn join_bundle(&self, user: &User, channel_id: &str, confirmed: bool) -> Result<JoinBundle, String> {
        if !confirmed {
            return Err("加入组网前需要在频道顶部确认（已阅读安全提示）".into());
        }
        let mesh = self.active(channel_id).await?;
        self.require_server_member(user, &mesh.server_id).await?;
        let node = self.node(&mesh).await?;
        let provider = provider_for(&node)?;
        let mut network = self.network(channel_id).await?;
        let bundle = provider
            .add_member(&mut network, &user.id, &user.username)
            .await?;
        let key = member_key(channel_id, &user.id);
        let ip = bundle
            .easytier
            .as_ref()
            .and_then(|j| j.ipv4.as_deref())
            .map(|ip| ip.split('/').next().unwrap_or(ip).to_string());
        if self.store.get::<MeshMember>(COL_MESH_MEMBERS, &key).await?.is_none() {
            self.store
                .put(
                    COL_MESH_MEMBERS,
                    &key,
                    &MeshMember {
                        channel_id: channel_id.to_string(),
                        user_id: user.id.clone(),
                        state: "joined".into(),
                        virtual_ip: ip.clone(),
                        peer_info: None,
                        joined_at: now(),
                        last_seen: None,
                    },
                )
                .await?;
        }
        self.store.put(COL_NETWORKS, channel_id, &network).await?;
        Ok(bundle)
    }

    pub async fn heartbeat(&self, user: &User, channel_id: &str, beat: Heartbeat) -> Result<(), String> {
        let mesh = self.active(channel_id).await?;
        self.require_server_member(user, &mesh.server_id).await?;
        let key = member_key(channel_id, &user.id);
        let mut member: MeshMember = self
            .store
            .get(COL_MESH_MEMBERS, &key)
            .await?
            .ok_or_else(|| "还没有拉取过入网参数".to_string())?;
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
        self.store.put(COL_MESH_MEMBERS, &key, &member).await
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
            None => Ok(MeshInfo {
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
            }),
        }
    }

    /// UI info; any server member may look.
    pub async fn info(&self, user: &User, channel_id: &str) -> Result<MeshInfo, String> {
        let mesh = self.active(channel_id).await?;
        self.require_server_member(user, &mesh.server_id).await?;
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
