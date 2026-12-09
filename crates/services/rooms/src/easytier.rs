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

/// Probe peers (connector or discovery URLs): resolve, then TCP connect for
/// tcp://, a best-effort datagram for udp:// / quic://. Reports the fastest
/// reachable candidate; "assumed" when only UDP was probed.
pub async fn probe(peers: &[String]) -> NodeHealth {
    let mut best: Option<(u32, &str)> = None;
    let mut last_error = None;
    for peer in peers {
        let candidates = match resolve_candidates(peer).await {
            Ok(candidates) if !candidates.is_empty() => {
                log::debug!("e7: resolved {peer} -> {candidates:?}");
                candidates
            }
            Ok(candidates) => {
                last_error = Some(format!("{peer}: no candidate addresses"));
                log::warn!("e7: {peer} resolved to {candidates:?} (empty)");
                continue;
            }
            Err(error) => {
                log::warn!("e7: resolving {peer} failed: {error}");
                last_error = Some(error);
                continue;
            }
        };
        for candidate in candidates {
            let started = Instant::now();
            match probe_one(&candidate).await {
                Ok(kind) => {
                    let ms = started.elapsed().as_millis() as u32;
                    if best.map_or(true, |(b, _)| ms < b) {
                        best = Some((ms, kind));
                    }
                }
                Err(error) => last_error = Some(error),
            }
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
        "udp" | "quic" | "wg" => {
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

/// Is this a connector URL we can probe directly (not a discovery URL)?
pub fn is_connector(peer: &str) -> bool {
    matches!(
        peer.split_once("://").map(|(s, _)| s),
        Some("tcp" | "udp" | "quic" | "wg" | "ws" | "wss")
    )
}

/// Resolve an EasyTier peer URL to the connector URLs it yields.
///
/// Discovery URLs follow the EasyTier docs:
/// - http(s):// : 3xx -> candidate in Location (?target=... or raw); 200 -> one candidate per line
/// - txt://name : DNS TXT records, one candidate per line
/// - srv://name : DNS SRV records mapped through E7_SRV_PROTOCOLS (default tcp,udp)
/// - ring://    : in-process ring, cannot be probed
pub async fn resolve_candidates(peer: &str) -> Result<Vec<String>, String> {
    let direct = resolve_one(peer).await?;
    // A discovery record may point at another discovery URL (e.g. TXT -> srv://).
    let mut out = Vec::new();
    for candidate in direct {
        if is_connector(&candidate) {
            out.push(candidate);
        } else if let Ok(nested) = resolve_one(&candidate).await {
            out.extend(nested);
        } else {
            out.push(candidate);
        }
    }
    Ok(out)
}

async fn resolve_one(peer: &str) -> Result<Vec<String>, String> {
    let (scheme, rest) = peer
        .split_once("://")
        .ok_or_else(|| format!("bad peer {peer}"))?;
    let rest = rest.trim_end_matches('/');
    match scheme {
        "tcp" | "udp" | "quic" | "wg" | "ws" | "wss" => Ok(vec![peer.to_string()]),
        "http" | "https" => {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(4))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("http client: {e}"))?;
            let response = client
                .get(peer)
                .send()
                .await
                .map_err(|e| format!("GET {peer}: {e}"))?;
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| format!("{peer}: {status} without Location"))?;
                let candidate = location
                    .split_once("target=")
                    .map(|(_, t)| t.split('&').next().unwrap_or(t).to_string())
                    .unwrap_or_else(|| location.to_string());
                return Ok(vec![urldecode(&candidate)]);
            }
            let body = response
                .text()
                .await
                .map_err(|e| format!("{peer}: body: {e}"))?;
            Ok(body
                .lines()
                .map(str::trim)
                .filter(|l| l.contains("://"))
                .map(str::to_string)
                .collect())
        }
        "txt" => {
            let records = doh(rest, "TXT").await?;
            let mut out = Vec::new();
            for record in records {
                for line in unquote_txt(&record).lines() {
                    let line = line.trim();
                    if line.contains("://") {
                        out.push(line.to_string());
                    }
                }
            }
            Ok(out)
        }
        "srv" => {
            // EasyTier queries the _easytier service: _easytier._tcp.<name> and _easytier._udp.<name>.
            let name = rest.trim_end_matches('.');
            let mut out = Vec::new();
            for proto in ["tcp", "udp"] {
                let records = doh(&format!("_easytier.{proto}.{name}"), "SRV").await?;
                for record in records {
                    let trimmed = record.trim().trim_end_matches('.');
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 4 {
                        out.push(format!("{proto}://{}:{}", parts[3], parts[2]));
                    }
                }
            }
            Ok(out)
        }
        "ring" => Err("ring:// peers cannot be probed from outside".into()),
        other => Err(format!("unsupported scheme {other}://")),
    }
}

/// DNS-over-HTTPS lookup (default AliDNS; override with E7_DOH_URL containing {name} and {type}).
async fn doh(name: &str, record_type: &str) -> Result<Vec<String>, String> {
    let type_code = match record_type {
        "TXT" => "16",
        "SRV" => "33",
        _ => "1",
    };
    let template = std::env::var("E7_DOH_URL").unwrap_or_else(|_| {
        "https://dns.alidns.com/resolve?name={name}&type={type}".to_string()
    });
    let url = template
        .replace("{name}", name)
        .replace("{type}", type_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|e| format!("doh client: {e}"))?;
    let value: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("DoH {name} {record_type}: {e}"))?
        .json()
        .await
        .map_err(|e| format!("DoH {name} {record_type}: json: {e}"))?;
    let status = value.get("Status").and_then(|v| v.as_i64()).unwrap_or(-1);
    if status != 0 {
        return Err(format!("DoH {name} {record_type}: status {status}"));
    }
    Ok(value
        .get("Answer")
        .and_then(|a| a.as_array())
        .map(|answers| {
            answers
                .iter()
                .filter_map(|a| a.get("data").and_then(|d| d.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

/// TXT data comes back quoted with escaped quotes: "tcp://1.2.3.4:11010".
fn unquote_txt(data: &str) -> String {
    let trimmed = data.trim();
    let inner = trimmed
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(trimmed);
    // Drop backslash escapes, keep the character they protected.
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for c in inner.chars() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Minimal percent-decoding for Location targets.
fn urldecode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
            epoch: 0,
            rotated_at: Some(crate::model::now()),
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
        net.epoch = net.epoch.wrapping_add(1);
        net.rotated_at = Some(crate::model::now());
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        assert_eq!(net.epoch, 1, "members recorded with the old epoch must re-join");
        assert!(net.rotated_at.is_some());
        provider.delete(net).await.unwrap();
        assert_eq!(pool.allocate().unwrap(), "10.127.0.0/24", "subnet released");
        assert_eq!(probe(&["tcp://127.0.0.1:1".into()]).await.status, "unreachable");
        assert_eq!(probe(&["ring://x".into()]).await.status, "unreachable");
    }

    /// Tiny HTTP server answering a fixed response, for discovery URL tests.
    async fn serve(response: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf)).await;
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/peers")
    }

    #[tokio::test]
    async fn resolves_discovery_urls() {
        assert!(is_connector("tcp://1.2.3.4:11010"));
        assert!(!is_connector("txt://example.com"));

        let url = serve("HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\ntcp://127.0.0.1:11010\n").await;
        let candidates = resolve_candidates(&url).await.unwrap();
        assert_eq!(candidates, vec!["tcp://127.0.0.1:11010".to_string()]);

        let redirect = serve("HTTP/1.0 302 Found\r\nLocation: https://x/redirect?target=tcp%3A%2F%2F127.0.0.1%3A11011\r\n\r\n").await;
        let candidates = resolve_candidates(&redirect).await.unwrap();
        assert_eq!(candidates, vec!["tcp://127.0.0.1:11011".to_string()]);

        assert_eq!(unquote_txt("\"tcp://1.2.3.4:11010\""), "tcp://1.2.3.4:11010");
        assert_eq!(urldecode("tcp%3A%2F%2F1.2.3.4%3A11010"), "tcp://1.2.3.4:11010");
    }
}
