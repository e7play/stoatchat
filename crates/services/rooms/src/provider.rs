//! Provider abstraction shared by EasyTier and Headscale.

use async_trait::async_trait;

use crate::model::{JoinBundle, NetworkHandle, Node, NodeHealth, ProviderType};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MemberStatus {
    pub online: bool,
    pub virtual_ip: Option<String>,
    /// "server" when the provider could tell, "heartbeat" otherwise.
    pub source: String,
}

#[async_trait]
pub trait NetworkProvider: Send + Sync {
    fn kind(&self) -> ProviderType;
    fn node(&self) -> &Node;

    /// Reserve a network for a room. `region_peers` are the relay nodes of the room's region.
    async fn create(
        &self,
        room_id: &str,
        region_peers: Vec<String>,
    ) -> Result<NetworkHandle, String>;

    /// Register a member and produce what the launcher needs to join.
    async fn add_member(
        &self,
        net: &mut NetworkHandle,
        user_id: &str,
        username: &str,
    ) -> Result<JoinBundle, String>;

    async fn remove_member(&self, net: &mut NetworkHandle, user_id: &str) -> Result<(), String>;

    /// Server-side view if the provider has one (Headscale); EasyTier relies on heartbeats.
    async fn member_status(
        &self,
        _net: &NetworkHandle,
        _user_id: &str,
    ) -> Result<Option<MemberStatus>, String> {
        Ok(None)
    }

    /// New network secret; every member has to re-join.
    async fn rotate_secret(&self, net: &mut NetworkHandle) -> Result<(), String>;

    async fn delete(&self, net: NetworkHandle) -> Result<(), String>;

    /// Probe the node itself.
    async fn health(&self) -> NodeHealth;
}
