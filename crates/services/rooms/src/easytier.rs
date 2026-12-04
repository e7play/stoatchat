//! EasyTier provider: pure computation, no control plane.
//!
//! Room = network-name + random secret + one /24; members get fixed host
//! addresses; the launcher runs easytier-core with the peers of the region.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::model::{
    hostname_for, now, EasyTierJoin, JoinBundle, NetworkHandle, Node, NodeHealth, ProviderType,
};
use crate::pool::SubnetPool;
use crate::provider::{MemberStatus, NetworkProvider};

pub struct EasyTierProvider {
    node: Node,
    pool: Arc<SubnetPool>,
}

/// Subnet pool a node hands out: first configured, else the default /16.
pub fn rooms_default_pool_cidr(node: &Node) -> String {
    node.subnet_pool
        .first()
        .cloned()
        .unwrap_or_else(|| "10.127.0.0/16".to_string())
}

impl EasyTierProvider {
    pub fn new(node: Node, pool: Arc<SubnetPool>) -> Self {
        Self { node, pool }
    }

    pub fn pool(&self) -> Arc<SubnetPool> {
        self.pool.clone()
    }
}

/// Probe peers: TCP connect for tcp://, a best-effort datagram for udp://.
/// Reports the fastest reachable peer; "assumed" when only UDP was probed.
pub async fn probe(peers: &[String]) -> NodeHealth {
    let mut best: Option<(u32, &str)> = None;
    let mut last_error = None;
    for peer in peers {
        let started = Instant::now();
        match probe_one(peer).await {
            Ok(kind) => {
                let ms = started.elapsed().as_millis() as u32;
                if best.map_or(true, |(b, _)| ms < b) {
                    best = Some((ms, kind));
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    match best {
        Some((ms, "tcp")) => NodeHealth {
            status: "ok".into(),
            latency_ms: Some(ms),
            geo: None,
            checked_at: Some(now()),
            error: None,
        },
        Some((ms, _)) => NodeHealth {
            status: "assumed".into(),
            latency_ms: Some(ms),
            geo: None,
            checked_at: Some(now()),
            error: None,
        },
        None => NodeHealth {
            status: "unreachable".into(),
            latency_ms: None,
            geo: None,
            checked_at: Some(now()),
            error: Some(last_error.unwrap_or_else(|| "no peers configured".into())),
        },
    }
}

async fn probe_one(peer: &str) -> Result<&'static str, String> {
    let (scheme, rest) = peer.split_once("://").ok_or_else(|| format!("bad peer {peer}"))?;
    let host_port = rest.trim_end_matches('/');
    match scheme {
        "tcp" | "ws" | "wss" => {
            let mut addr = host_port.to_string();
            if !addr.contains(':') {
                addr.push_str(":11010");
            }
            let stream = tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(&addr))
                .await
                .map_err(|_| format!("timeout connecting to {addr}"))?
                .map_err(|e| format!("{addr}: {e}"))?;
            drop(stream);
            Ok("tcp")
        }
        "udp" => {
            let socket = tokio::net::UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|e| format!("bind: {e}"))?;
            socket
                .send_to(&[0u8; 1], host_port)
                .await
                .map_err(|e| format!("{host_port}: {e}"))?;
            Ok("udp")
        }
        other => Err(format!("unsupported scheme {other}://")),
    }
}

#[async_trait]
impl NetworkProvider for EasyTierProvider {
    fn kind(&self) -> ProviderType {
        ProviderType::Easytier
    }

    fn node(&self) -> &Node {
        &self.node
    }

    async fn create(
        &self,
        room_id: &str,
        region_peers: Vec<String>,
    ) -> Result<NetworkHandle, String> {
        let subnet = self
            .pool
            .allocate()
            .ok_or_else(|| "subnet pool exhausted".to_string())?;
        Ok(NetworkHandle {
            room_id: room_id.to_string(),
            node_id: self.node.id.clone(),
            provider: ProviderType::Easytier,
            network_name: format!("e7-room-{}", room_id.to_lowercase()),
            network_secret: nanoid::nanoid!(32),
            subnet: Some(subnet),
            provider_ref: None,
            pool_cidr: Some(rooms_default_pool_cidr(&self.node)),
            peers: if region_peers.is_empty() {
                self.node.peers.clone()
            } else {
                region_peers
            },
            assigned: Vec::new(),
        })
    }

    async fn add_member(
        &self,
        net: &mut NetworkHandle,
        user_id: &str,
        username: &str,
    ) -> Result<JoinBundle, String> {
        let ip = net
            .assign_ip(user_id)
            .ok_or_else(|| "room subnet is full".to_string())?;
        Ok(JoinBundle {
            provider: ProviderType::Easytier,
            easytier: Some(EasyTierJoin {
                network_name: net.network_name.clone(),
                network_secret: net.network_secret.clone(),
                ipv4: Some(format!("{ip}/24")),
                hostname: hostname_for(username),
                peers: net.peers.clone(),
            }),
            headscale: None,
            expires_at: None,
        })
    }

    async fn remove_member(&self, net: &mut NetworkHandle, user_id: &str) -> Result<(), String> {
        net.release_ip(user_id);
        Ok(())
    }

    async fn member_status(
        &self,
        _net: &NetworkHandle,
        _user_id: &str,
    ) -> Result<Option<MemberStatus>, String> {
        Ok(None)
    }

    async fn rotate_secret(&self, net: &mut NetworkHandle) -> Result<(), String> {
        net.network_secret = nanoid::nanoid!(32);
        Ok(())
    }

    async fn delete(&self, net: NetworkHandle) -> Result<(), String> {
        if let Some(subnet) = net.subnet.as_deref() {
            self.pool.release(subnet);
        }
        Ok(())
    }

    async fn health(&self) -> NodeHealth {
        probe(&self.node.peers).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn room_lifecycle() {
        let mut node = Node::new_official(ProviderType::Easytier, "test".into(), "cn".into());
        node.peers = vec!["tcp://127.0.0.1:1".into()];
        let pool = Arc::new(SubnetPool::new("10.127.0.0/16").unwrap());
        let provider = EasyTierProvider::new(node, pool.clone());
        let mut net = provider.create("01ROOM", vec![]).await.unwrap();
        assert_eq!(net.network_name, "e7-room-01room");
        let bundle = provider.add_member(&mut net, "u1", "星野").await.unwrap();
        let join = bundle.easytier.unwrap();
        assert_eq!(join.ipv4.as_deref(), Some("10.127.0.2/24"), "first host of 10.127.0.0/24");
        assert_eq!(join.hostname, "e7-player", "non-ascii names fall back");
        let old = net.network_secret.clone();
        provider.rotate_secret(&mut net).await.unwrap();
        assert_ne!(net.network_secret, old);
        provider.delete(net).await.unwrap();
        assert_eq!(pool.allocate().unwrap(), "10.127.0.0/24", "subnet released");
        assert_eq!(probe(&["tcp://127.0.0.1:1".into()]).await.status, "unreachable");
    }
}
