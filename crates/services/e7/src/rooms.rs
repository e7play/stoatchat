//! Rooms: lifecycle, scope checks, membership, join bundles, heartbeats.

use std::sync::Arc;

use mongodb::bson::doc;
use revolt_database::{Database, User, AMQP};
use revolt_rooms::easytier::EasyTierProvider;
use revolt_rooms::model::{hostname_for, now, JoinBundle, NetworkHandle, Node, ProviderType};
use revolt_rooms::pool::SubnetPool;
use revolt_rooms::provider::NetworkProvider;
use serde::{Deserialize, Serialize};

use crate::store::{Store, COL_INVITES, COL_MEMBERS, COL_NETWORKS, COL_PROVIDERS, COL_ROOMS};

pub const STALE_AFTER_SECS: u64 = 90;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Scope {
    Public,
    Invite,
    Server {
        server: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Room {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    pub region: String,
    pub node_id: String,
    pub scope: Scope,
    pub max_members: u8,
    pub owner_id: String,
    /// active | closed
    pub status: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomMember {
    pub room_id: String,
    pub user_id: String,
    /// owner | member
    pub role: String,
    /// joined | connecting | online | offline
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ip: Option<String>,
    /// JSON string: peers / latency reported by the launcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_info: Option<String>,
    pub joined_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

impl RoomMember {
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
            "connecting" => "connecting",
            "online" => "online",
            "offline" => "offline",
            _ => "joined",
        }
    }
}

fn parse_iso(s: &str) -> Option<iso8601_timestamp::Timestamp> {
    iso8601_timestamp::Timestamp::parse(s)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomInvite {
    pub code: String,
    pub room_id: String,
    pub created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeSummary {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProviderType,
    pub region: String,
    pub community: bool,
    pub health: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomView {
    #[serde(flatten)]
    pub room: Room,
    pub members: Vec<RoomMember>,
    pub node: NodeSummary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateRoom {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub game: Option<String>,
    #[serde(default = "default_region")]
    pub region: String,
    pub scope: Scope,
    #[serde(default = "default_max_members")]
    pub max_members: u8,
}

fn default_region() -> String {
    std::env::var("E7_DEFAULT_REGION").unwrap_or_else(|_| "cn".into())
}
fn default_max_members() -> u8 {
    8
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JoinBody {
    #[serde(default)]
    pub code: Option<String>,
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
// Provider registry

// One allocator per CIDR, shared with store.init()'s resync so restarts never re-carve live subnets.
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
        ProviderType::Headscale => Err("Headscale 节点将在 P2 开放".into()),
    }
}

/// Approved, healthy nodes of a region: official before community, default first.
pub async fn nodes_for_region(store: &Store, region: &str) -> Result<Vec<Node>, String> {
    let mut nodes: Vec<Node> = store
        .list(COL_PROVIDERS, doc! { "region": region, "status": "approved" })
        .await?;
    nodes.retain(|n| n.health.as_ref().map_or(true, |h| h.status != "unreachable"));
    nodes.sort_by_key(|n| (!n.is_default, n.community));
    Ok(nodes)
}

/// Peers the launcher should connect to for a region (max 4, official first).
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

pub struct Rooms<'a> {
    pub store: &'a Store,
    pub db: &'a Database,
    pub amqp: &'a AMQP,
}

impl<'a> Rooms<'a> {
    pub async fn create(&self, owner: &User, req: CreateRoom) -> Result<RoomView, String> {
        let name = req.name.trim();
        if name.is_empty() || name.chars().count() > 32 {
            return Err("房间名需要 1–32 个字符".into());
        }
        if req.max_members < 2 {
            return Err("人数上限至少为 2".into());
        }
        if !matches!(req.region.as_str(), "cn" | "intl") {
            return Err("region 只能是 cn 或 intl".into());
        }
        if let Scope::Server { server, channel } = &req.scope {
            self.db
                .fetch_member(server, &owner.id)
                .await
                .map_err(|_| "你不在该服务器里，不能创建仅服务器可见的房间".to_string())?;
            if let Some(channel_id) = channel {
                let channel_model = self
                    .db
                    .fetch_channel(channel_id)
                    .await
                    .map_err(|_| "频道不存在".to_string())?;
                let belongs = matches!(
                    &channel_model,
                    revolt_database::Channel::TextChannel { server: s, .. } if s == server
                );
                if !belongs {
                    return Err("该频道不属于所选服务器".into());
                }
            }
        }

        let nodes = nodes_for_region(self.store, &req.region).await?;
        let node = nodes
            .first()
            .ok_or_else(|| format!("区域 {} 还没有可用节点，管理员需先 /node add", req.region))?
            .clone();
        let provider = provider_for(&node)?;
        let room_id = ulid::Ulid::new().to_string();
        let mut network = provider
            .create(&room_id, region_peers(&nodes))
            .await?;

        let room = Room {
            id: room_id.clone(),
            name: name.to_string(),
            description: req.description,
            game: req.game,
            region: req.region.clone(),
            node_id: node.id.clone(),
            scope: req.scope,
            max_members: req.max_members,
            owner_id: owner.id.clone(),
            status: "active".into(),
            created_at: now(),
        };

        // Owner joins immediately.
        let bundle = provider
            .add_member(&mut network, &owner.id, &owner.username)
            .await?;
        let _ = bundle;
        self.store.put(COL_ROOMS, &room.id, &room).await?;
        self.store.put(COL_NETWORKS, &room.id, &network).await?;
        self.store
            .put(
                COL_MEMBERS,
                &member_key(&room.id, &owner.id),
                &RoomMember {
                    room_id: room.id.clone(),
                    user_id: owner.id.clone(),
                    role: "owner".into(),
                    state: "joined".into(),
                    virtual_ip: network
                        .assigned
                        .iter()
                        .find(|(u, _)| u == &owner.id)
                        .map(|(_, ip)| ip.clone()),
                    peer_info: None,
                    joined_at: now(),
                    last_seen: None,
                },
            )
            .await?;

        self.view(&room).await
    }

    pub async fn join(&self, user: &User, room_id: &str, code: Option<&str>) -> Result<RoomView, String> {
        let room = self.active_room(room_id).await?;
        self.authorise_join(user, &room, code).await?;

        let key = member_key(&room.id, &user.id);
        if self.store.get::<RoomMember>(COL_MEMBERS, &key).await?.is_some() {
            return self.view(&room).await;
        }
        let members = self.members(&room.id).await?;
        if members.len() >= room.max_members as usize {
            return Err("房间已满".into());
        }

        let node = self.node(&room).await?;
        let provider = provider_for(&node)?;
        let mut network = self.network(&room).await?;
        let bundle = provider
            .add_member(&mut network, &user.id, &user.username)
            .await?;
        self.store.put(COL_NETWORKS, &room.id, &network).await?;
        self.store
            .put(
                COL_MEMBERS,
                &key,
                &RoomMember {
                    room_id: room.id.clone(),
                    user_id: user.id.clone(),
                    role: "member".into(),
                    state: "joined".into(),
                    virtual_ip: bundle.easytier.as_ref().and_then(|j| j.ipv4.as_deref()).map(|ip| ip.split('/').next().unwrap_or(ip).to_string()),
                    peer_info: None,
                    joined_at: now(),
                    last_seen: None,
                },
            )
            .await?;
        self.view(&room).await
    }

    pub async fn leave(&self, user: &User, room_id: &str) -> Result<(), String> {
        let room = self.active_room(room_id).await?;
        if room.owner_id == user.id {
            return Err("房主请关闭房间而不是离开".into());
        }
        let node = self.node(&room).await?;
        let provider = provider_for(&node)?;
        let mut network = self.network(&room).await?;
        provider.remove_member(&mut network, &user.id).await?;
        self.store.put(COL_NETWORKS, &room.id, &network).await?;
        self.store.delete(COL_MEMBERS, &member_key(&room.id, &user.id)).await?;
        Ok(())
    }

    pub async fn close(&self, user: &User, room_id: &str) -> Result<(), String> {
        let mut room = self.active_room(room_id).await?;
        if room.owner_id != user.id && !crate::commands::is_admin(&user.id) {
            return Err("只有房主能关闭房间".into());
        }
        let node = self.node(&room).await?;
        let provider = provider_for(&node)?;
        let network = self.network(&room).await?;
        provider.delete(network).await?;
        room.status = "closed".into();
        self.store.put(COL_ROOMS, &room.id, &room).await?;
        self.store.delete(COL_NETWORKS, &room.id).await?;
        for member in self.members(&room.id).await? {
            self.store
                .delete(COL_MEMBERS, &member_key(&room.id, &member.user_id))
                .await?;
        }
        Ok(())
    }

    /// Let a member pick a specific host address inside the room's /24 (must be free).
    pub async fn set_my_ip(&self, user: &User, room_id: &str, ip: &str) -> Result<RoomView, String> {
        let room = self.active_room(room_id).await?;
        let mut network = self.network(&room).await?;
        let key = member_key(&room.id, &user.id);
        let mut member: RoomMember = self
            .store
            .get(COL_MEMBERS, &key)
            .await?
            .ok_or_else(|| "你还没有加入这个房间".to_string())?;
        let subnet = network.subnet.as_deref().ok_or("这个房间没有固定网段")?;
        let prefix = subnet.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_default();
        let host = ip.trim().trim_end_matches("/24");
        let octets: Vec<u32> = host.split('.').filter_map(|o| o.parse::<u32>().ok()).collect();
        if octets.len() != 4 || !host.starts_with(&prefix) {
            return Err(format!("IP 必须在房间网段 {prefix}.0/24 内"));
        }
        let last = octets[3];
        if !(2..=254).contains(&last) {
            return Err("主机位必须在 2–254 之间".to_string());
        }
        if network.assigned.iter().any(|(u, i)| u != &user.id && i.as_str() == host) {
            return Err(format!("{host} 已被其他成员占用"));
        }
        network.assigned.retain(|(u, _)| u != &user.id);
        network.assigned.push((user.id.clone(), host.to_string()));
        member.virtual_ip = Some(host.to_string());
        self.store.put(COL_NETWORKS, &room.id, &network).await?;
        self.store.put(COL_MEMBERS, &key, &member).await?;
        self.view(&room).await
    }

    /// Join by invite code (the code alone proves access; room id comes from the invite).
    pub async fn join_with_code(&self, user: &User, code: &str) -> Result<RoomView, String> {
        let invite: RoomInvite = self
            .store
            .get(COL_INVITES, code)
            .await?
            .ok_or_else(|| "邀请码无效".to_string())?;
        if let Some(expires) = invite.expires_at.as_deref() {
            if parse_iso(expires).map(std::time::SystemTime::from).map(|t| t.elapsed().is_err()).unwrap_or(true) {
                return Err("邀请码已过期".into());
            }
        }
        let view = self.join(user, &invite.room_id, Some(code)).await?;
        let mut invite = invite;
        invite.uses += 1;
        self.store.put(COL_INVITES, &invite.code, &invite).await?;
        Ok(view)
    }

    /// Resolve an invite code to its room (for the "join via code" page).
    pub async fn resolve_invite(&self, code: &str) -> Result<RoomView, String> {
        let invite: RoomInvite = self
            .store
            .get(COL_INVITES, code)
            .await?
            .ok_or_else(|| "邀请码无效".to_string())?;
        let room = self.active_room(&invite.room_id).await?;
        self.view(&room).await
    }

    /// Create an invite for a room (members only).
    pub async fn invite(&self, user: &User, room_id: &str, max_uses: Option<u32>) -> Result<RoomInvite, String> {
        let room = self.active_room(room_id).await?;
        let is_member = self
            .store
            .get::<RoomMember>(COL_MEMBERS, &member_key(&room.id, &user.id))
            .await?
            .is_some();
        if !is_member && !crate::commands::is_admin(&user.id) {
            return Err("只有房间成员能生成邀请".into());
        }
        create_invite(self.store, &room, &user.id, max_uses).await
    }

    pub async fn join_bundle(&self, user: &User, room_id: &str) -> Result<JoinBundle, String> {
        let room = self.active_room(room_id).await?;
        self.store
            .get::<RoomMember>(COL_MEMBERS, &member_key(&room.id, &user.id))
            .await?
            .ok_or_else(|| "你还没有加入这个房间".to_string())?;
        let node = self.node(&room).await?;
        let provider = provider_for(&node)?;
        let mut network = self.network(&room).await?;
        provider
            .add_member(&mut network, &user.id, &user.username)
            .await
    }

    pub async fn heartbeat(&self, user: &User, room_id: &str, beat: Heartbeat) -> Result<(), String> {
        let room = self.active_room(room_id).await?;
        let key = member_key(&room.id, &user.id);
        let mut member: RoomMember = self
            .store
            .get(COL_MEMBERS, &key)
            .await?
            .ok_or_else(|| "你还没有加入这个房间".to_string())?;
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
            member.peer_info = Some(
                serde_json::to_string(&peers).map_err(|e| e.to_string())?,
            );
        }
        if member.state == "online" || member.state == "connecting" {
            member.last_seen = Some(now());
        } else {
            member.last_seen = None;
        }
        self.store.put(COL_MEMBERS, &key, &member).await
    }

    pub async fn mine(&self, user: &User) -> Result<Vec<RoomView>, String> {
        let members = self
            .store
            .list::<RoomMember>(COL_MEMBERS, doc! { "user_id": user.id.as_str() })
            .await?;
        let mut views = Vec::new();
        for member in members {
            if let Ok(Some(view)) = self.view_by_id(&member.room_id).await {
                views.push(view);
            }
        }
        Ok(views)
    }

    pub async fn public_list(&self) -> Result<Vec<RoomView>, String> {
        let rooms: Vec<Room> = self
            .store
            .list(COL_ROOMS, doc! { "status": "active", "scope.type": "public" })
            .await?;
        let mut views = Vec::new();
        for room in rooms {
            if let Ok(view) = self.view(&room).await {
                views.push(view);
            }
        }
        Ok(views)
    }

    pub async fn get(&self, user: &User, room_id: &str) -> Result<RoomView, String> {
        let room = self.active_room(room_id).await?;
        let member = self
            .store
            .get::<RoomMember>(COL_MEMBERS, &member_key(&room.id, &user.id))
            .await?;
        if member.is_none() {
            match &room.scope {
                Scope::Public => {}
                Scope::Server { server, .. } => {
                    self.db
                        .fetch_member(server, &user.id)
                        .await
                        .map_err(|_| "这个房间只对服务器成员可见".to_string())?;
                }
                Scope::Invite => return Err("这个房间需要邀请".into()),
            }
        }
        self.view(&room).await
    }

    // -- helpers -------------------------------------------------------------

    async fn active_room(&self, room_id: &str) -> Result<Room, String> {
        let room: Room = self
            .store
            .get(COL_ROOMS, room_id)
            .await?
            .ok_or_else(|| "房间不存在".to_string())?;
        if room.status != "active" {
            return Err("房间已关闭".into());
        }
        Ok(room)
    }

    async fn authorise_join(&self, user: &User, room: &Room, code: Option<&str>) -> Result<(), String> {
        match &room.scope {
            Scope::Public => Ok(()),
            Scope::Invite => {
                let code = code.ok_or_else(|| "这个房间需要邀请码".to_string())?;
                let invite: RoomInvite = self
                    .store
                    .get(COL_INVITES, code)
                    .await?
                    .ok_or_else(|| "邀请码无效".to_string())?;
                if invite.room_id != room.id {
                    return Err("邀请码不属于这个房间".into());
                }
                if invite.max_uses.map_or(false, |max| invite.uses >= max) {
                    return Err("邀请码已用完".into());
                }
                Ok(())
            }
            Scope::Server { server, .. } => self
                .db
                .fetch_member(server, &user.id)
                .await
                .map(|_| ())
                .map_err(|_| "只有该服务器成员能加入".to_string()),
        }
    }

    async fn node(&self, room: &Room) -> Result<Node, String> {
        self.store
            .get(COL_PROVIDERS, &room.node_id)
            .await?
            .ok_or_else(|| "房间所用节点已被删除".to_string())
    }

    async fn network(&self, room: &Room) -> Result<NetworkHandle, String> {
        self.store
            .get(COL_NETWORKS, &room.id)
            .await?
            .ok_or_else(|| "房间网络不存在".to_string())
    }

    async fn members(&self, room_id: &str) -> Result<Vec<RoomMember>, String> {
        self.store.list(COL_MEMBERS, doc! { "room_id": room_id }).await
    }

    async fn view_by_id(&self, room_id: &str) -> Result<Option<RoomView>, String> {
        match self.store.get::<Room>(COL_ROOMS, room_id).await? {
            Some(room) => self.view(&room).await.map(Some),
            None => Ok(None),
        }
    }

    async fn view(&self, room: &Room) -> Result<RoomView, String> {
        let node = self.node(room).await.ok();
        Ok(RoomView {
            room: room.clone(),
            members: self.members(&room.id).await?,
            node: NodeSummary {
                name: node.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
                kind: node.as_ref().map(|n| n.kind).unwrap_or(ProviderType::Easytier),
                region: node.as_ref().map(|n| n.region.clone()).unwrap_or_default(),
                community: node.as_ref().map(|n| n.community).unwrap_or(false),
                health: node
                    .as_ref()
                    .and_then(|n| n.health.as_ref().map(|h| h.status.clone()))
                    .unwrap_or_else(|| "unknown".into()),
            },
        })
    }
}

pub fn member_key(room_id: &str, user_id: &str) -> String {
    format!("{room_id}:{user_id}")
}

/// Create an invite code for a room.
pub async fn create_invite(store: &Store, room: &Room, by: &str, max_uses: Option<u32>) -> Result<RoomInvite, String> {
    let invite = RoomInvite {
        code: nanoid::nanoid!(10),
        room_id: room.id.clone(),
        created_by: by.to_string(),
        max_uses,
        uses: 0,
        expires_at: None,
    };
    store.put(COL_INVITES, &invite.code, &invite).await?;
    Ok(invite)
}

pub fn hostname(username: &str) -> String {
    hostname_for(username)
}
