//! Serialisable models. Field names are the on-disk (Mongo) names.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderType {
    Easytier,
    Headscale,
}

impl ProviderType {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "easytier" | "et" => Some(Self::Easytier),
            "headscale" | "hs" => Some(Self::Headscale),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Easytier => "easytier",
            Self::Headscale => "headscale",
        }
    }
}

/// Lifecycle of a relay / provider node. Community nodes start as Pending.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    #[default]
    Pending,
    Approved,
    Disabled,
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct NodeHealth {
    pub status: String,
    pub latency_ms: Option<u32>,
    /// Country / region reported by the probe (geo lookup), for admins to verify region claims.
    pub geo: Option<String>,
    pub checked_at: Option<String>,
    pub error: Option<String>,
}

/// Credentials we issue to relay nodes so they form the "e7 relay mesh".
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshCredential {
    pub network_name: String,
    pub network_secret: String,
}

/// A provider entry (rooms_providers collection).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ProviderType,
    pub name: String,
    pub region: String,
    /// EasyTier peer addresses the launcher passes to --peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    /// EasyTier subnets this node hands out, CIDR notation ("10.127.0.0/16").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subnet_pool: Vec<String>,
    /// Headscale API url + encrypted api key (stored encrypted at rest by the caller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// Headscale: the url the MEMBERS' clients use as `--login-server` (defaults to `url`).
    /// Differs from `url` when the api reaches the control plane inside the compose
    /// network (http://headscale:8080) while clients go through a public / VM-facing address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_server: Option<String>,
    #[serde(default)]
    pub community: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub status: NodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<MeshCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<NodeHealth>,
    #[serde(default)]
    pub is_default: bool,
    /// Consecutive failed health probes (auto-disable at 3).
    #[serde(default)]
    pub failures: u32,
    /// Last successful /node test; approve requires one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested_at: Option<String>,
    pub created_at: String,
}

impl Node {
    pub fn new_official(kind: ProviderType, name: String, region: String) -> Self {
        Self {
            id: ulid::Ulid::new().to_string(),
            kind,
            name,
            region,
            peers: Vec::new(),
            subnet_pool: Vec::new(),
            url: None,
            secret: None,
            login_server: None,
            community: false,
            owner: None,
            status: NodeStatus::Approved,
            mesh: None,
            bandwidth: None,
            health: None,
            is_default: false,
            failures: 0,
            tested_at: None,
            created_at: iso8601_timestamp::Timestamp::now_utc().to_string(),
        }
    }

    pub fn new_community(kind: ProviderType, name: String, region: String, owner: String) -> Self {
        let mut node = Self::new_official(kind, name, region);
        node.community = true;
        node.owner = Some(owner);
        node.status = NodeStatus::Pending;
        node.mesh = Some(MeshCredential {
            network_name: format!("e7-node-{}", node.id.to_lowercase()),
            network_secret: nanoid::nanoid!(32),
        });
        node
    }

    /// Usable for rooms: approved, and healthy unless never probed yet (official nodes).
    pub fn selectable(&self, region: &str) -> bool {
        self.status == NodeStatus::Approved
            && self.region == region
            && self.health.as_ref().map_or(true, |h| h.status != "unreachable")
    }
}

/// Per-room network state (rooms_networks collection).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkHandle {
    pub room_id: String,
    pub node_id: String,
    pub provider: ProviderType,
    pub network_name: String,
    pub network_secret: String,
    /// "10.127.42.0/24" (EasyTier); Headscale assigns addresses itself.
    pub subnet: Option<String>,
    /// Headscale user id, if any.
    pub provider_ref: Option<String>,
    /// Subnet pool this network was carved from ("10.127.0.0/16"), for restart resync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_cidr: Option<String>,
    /// Peers from the room's region (official first), passed to --peers.
    #[serde(default)]
    pub peers: Vec<String>,
    /// user_id -> virtual ip (without prefix), EasyTier only.
    #[serde(default)]
    pub assigned: Vec<(String, String)>,
    /// EasyTier: bumped by rotate_secret; a member record with an older epoch must re-join.
    #[serde(default)]
    pub epoch: u32,
    /// EasyTier: when the secret was last rotated (input to the scheduled rotation in the health loop).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_at: Option<String>,
}

impl NetworkHandle {
    /// Next free host address in the /24, skipping network/broadcast and assigned ones.
    pub fn assign_ip(&mut self, user_id: &str) -> Option<String> {
        if let Some(ip) = self.assigned.iter().find(|(u, _)| u == user_id).map(|(_, ip)| ip.clone()) {
            return Some(ip);
        }
        let subnet = self.subnet.as_deref()?;
        let (base, prefix) = subnet.split_once('/')?;
        if prefix != "24" {
            return None;
        }
        let octets: Vec<u8> = base
            .split('.')
            .map(|o| o.parse::<u8>().ok())
            .collect::<Option<Vec<_>>>()?;
        if octets.len() != 4 {
            return None;
        }
        for host in 2u8..=254u8 {
            let candidate = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], host);
            if self.assigned.iter().all(|(_, ip)| ip != &candidate) {
                self.assigned.push((user_id.to_string(), candidate.clone()));
                return Some(candidate);
            }
        }
        None
    }

    pub fn release_ip(&mut self, user_id: &str) {
        self.assigned.retain(|(u, _)| u != user_id);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EasyTierJoin {
    pub network_name: String,
    pub network_secret: String,
    /// "10.127.42.7/24"
    pub ipv4: Option<String>,
    pub hostname: String,
    pub peers: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeadscaleJoin {
    pub login_server: String,
    pub auth_key: String,
    pub hostname: String,
}

/// What the launcher receives from GET /rooms/:id/members/@me/join-bundle.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct JoinBundle {
    pub provider: ProviderType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub easytier: Option<EasyTierJoin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headscale: Option<HeadscaleJoin>,
    pub expires_at: Option<String>,
}

/// One entry of the runtime manifest (runtimes collection).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeEntry {
    pub name: String,
    pub platform: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// zip | msi | pkg | deb | system
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    pub updated_by: String,
    pub updated_at: String,
}

pub const RUNTIME_PLATFORMS: &[&str] = &[
    "linux-x86_64",
    "linux-aarch64",
    "win32-x86_64",
    "darwin-x86_64",
    "darwin-arm64",
];

/// Download hosts we accept for runtime entries (supply-chain allowlist).
pub const RUNTIME_URL_ALLOWLIST: &[&str] = &[
    "https://github.com/EasyTier/EasyTier/releases/",
    "https://pkgs.tailscale.com/",
    "https://tailscale.com/",
];

pub fn runtime_url_allowed(url: &str) -> bool {
    if RUNTIME_URL_ALLOWLIST.iter().any(|prefix| url.starts_with(prefix)) {
        return true;
    }
    // Extra trusted mirrors (e.g. GitHub proxies reachable from China), comma separated.
    // Safe because the launcher still verifies the official sha256 of every download.
    std::env::var("E7_RUNTIME_URL_EXTRA")
        .map(|extra| extra.split(',').any(|prefix| !prefix.trim().is_empty() && url.starts_with(prefix.trim())))
        .unwrap_or(false)
}

pub fn now() -> String {
    iso8601_timestamp::Timestamp::now_utc().to_string()
}

/// Hostname-safe tag for a user: "e7-<name>" with only [a-z0-9-].
pub fn hostname_for(username: &str) -> String {
    let clean: String = username
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() {
        "e7-player".to_string()
    } else {
        format!("e7-{clean}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigns_then_reuses_ip() {
        let mut net = NetworkHandle {
            room_id: "r".into(),
            node_id: "n".into(),
            provider: ProviderType::Easytier,
            network_name: "x".into(),
            network_secret: "s".into(),
            subnet: Some("10.127.42.0/24".into()),
            provider_ref: None,
            pool_cidr: None,
            peers: vec![],
            assigned: vec![],
            epoch: 0,
            rotated_at: None,
        };
        assert_eq!(net.assign_ip("a").as_deref(), Some("10.127.42.2"));
        assert_eq!(net.assign_ip("b").as_deref(), Some("10.127.42.3"));
        assert_eq!(net.assign_ip("a").as_deref(), Some("10.127.42.2"), "stable per user");
        net.release_ip("a");
        assert_eq!(net.assign_ip("c").as_deref(), Some("10.127.42.2"));
    }

    #[test]
    fn hostname_and_allowlist() {
        assert_eq!(hostname_for("星野 Test"), "e7-test");
        assert!(runtime_url_allowed("https://github.com/EasyTier/EasyTier/releases/download/v1/a.zip"));
        assert!(!runtime_url_allowed("https://evil.example/EasyTier.zip"));
    }
}
