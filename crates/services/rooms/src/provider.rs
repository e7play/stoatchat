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

    /// Server-side view of several members at once (one control-plane round trip
    /// for Headscale). Default: ask per member.
    async fn members_status(
        &self,
        net: &NetworkHandle,
        user_ids: &[String],
    ) -> Result<Vec<(String, MemberStatus)>, String> {
        let mut out = Vec::new();
        for user_id in user_ids {
            if let Some(status) = self.member_status(net, user_id).await? {
                out.push((user_id.clone(), status));
            }
        }
        Ok(out)
    }

    /// Re-assert the isolation rules on the control plane (Headscale: regenerate the
    /// ACL from the live rooms). No-op for providers without a control plane.
    async fn sync_policy(&self) -> Result<(), String> {
        Ok(())
    }

    /// Periodic housekeeping (health loop): drop stale state on the control plane.
    async fn reconcile(&self, _net: &NetworkHandle) -> Result<(), String> {
        Ok(())
    }

    /// Control plane only: delete everything in this room that belongs to none of
    /// `known_user_ids`. Our clients always register as the member's hostname, so an
    /// unknown node is someone running a client of their own with a leaked credential.
    async fn prune_unknown(&self, _net: &NetworkHandle, _known_user_ids: &[String]) -> Result<(), String> {
        Ok(())
    }

    /// New network secret; every member has to re-join.
    async fn rotate_secret(&self, net: &mut NetworkHandle) -> Result<(), String>;

    async fn delete(&self, net: NetworkHandle) -> Result<(), String>;

    /// Probe the node itself.
    async fn health(&self) -> NodeHealth;
}
