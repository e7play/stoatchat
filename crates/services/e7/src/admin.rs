//! Executes /node and /runtime commands against the store. Returns reply text.
//! (/links is handled in `crate::config`.)

use std::net::IpAddr;
use std::time::Duration;

use mongodb::bson::doc;
use revolt_database::{Database, User, AMQP};
use revolt_rooms::commands::Command;
use revolt_rooms::easytier;
use revolt_rooms::model::{now, Node, NodeHealth, NodeStatus, ProviderType, RuntimeEntry, RUNTIME_PLATFORMS};

use crate::commands as registry;
use crate::crypto;
use crate::store::{Store, COL_PROVIDERS, COL_RUNTIME_HISTORY, COL_RUNTIMES};
use crate::systembot;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuntimeHistory {
    pub entry: RuntimeEntry,
    pub replaced_at: String,
}

pub fn requires_admin(command: &Command) -> bool {
    !matches!(
        command,
        Command::NodeOffer { .. }
            | Command::NodeList
            | Command::NodeShow(_)
            | Command::NodeTest { .. }
            | Command::RuntimeList
    )
}

pub async fn execute(
    store: &Store,
    db: &Database,
    amqp: &AMQP,
    command: Command,
    by: &User,
) -> Result<String, String> {
    if requires_admin(&command) && !registry::is_admin(&by.id) {
        return Err("这个命令只对管理员开放".into());
    }
    match command {
        Command::NodeOffer {
            peers,
            name,
            region,
            bandwidth,
        } => {
            let owned: Vec<Node> = store
                .list(COL_PROVIDERS, doc! { "owner": by.id.as_str() })
                .await?;
            let mine: Vec<Node> = owned
                .into_iter()
                .filter(|n| n.status != NodeStatus::Rejected && n.status != NodeStatus::Disabled)
                .collect();
            if mine.len() >= 3 {
                return Err("每人最多提供 3 个社区节点".into());
            }
            let mut node = Node::new_community(ProviderType::Easytier, name, region.clone(), by.id.clone());
            node.peers = peers.clone();
            node.bandwidth = bandwidth;
            // Relay mesh: point the community node at the region's official peers.
            let officials: Vec<Node> = store
                .list(COL_PROVIDERS, doc! { "region": region.as_str(), "community": false, "status": "approved" })
                .await?;
            let upstream: Vec<String> = officials
                .iter()
                .flat_map(|n| n.peers.iter().cloned())
                .take(2)
                .collect();
            store.put(COL_PROVIDERS, &node.id, &node).await?;
            let mesh = node.mesh.clone().unwrap_or(revolt_rooms::model::MeshCredential {
                network_name: format!("e7-node-{}", node.id.to_lowercase()),
                network_secret: nanoid::nanoid!(32),
            });
            let mut cmd = format!(
                "easytier-core --network-name {} --network-secret {}",
                mesh.network_name, mesh.network_secret
            );
            if !upstream.is_empty() {
                cmd.push_str(&format!(" --peers {}", upstream.join(",")));
            }
            Ok(format!(
                "已登记社区节点 **{}**（{}，{}），状态：待审核。ID：`{}`

在你的服务器上运行（需 root；systemd 一键安装见 EasyTier 文档）：
```\n{}\n```
跑起来后等管理员 `/node test {}` 通过即可上线。最多可提供 3 个节点。",
                node.name, node.region, node.peers.join(", "), node.id, cmd, node.id
            ))
        }
        Command::NodeAddEasyTier {
            peers,
            name,
            region,
            pool,
        } => {
            let existing: Vec<Node> = store.list(COL_PROVIDERS, doc! { "name": name.as_str() }).await?;
            if !existing.is_empty() {
                return Err(format!("节点名 **{}** 已存在，换一个名字", name));
            }
            let mut node = Node::new_official(ProviderType::Easytier, name, region);
            node.peers = peers;
            if let Some(cidr) = pool {
                revolt_rooms::pool::SubnetPool::new(&cidr)?;
                node.subnet_pool = vec![cidr];
            }
            node.mesh = Some(revolt_rooms::model::MeshCredential {
                network_name: format!("e7-node-{}", node.id.to_lowercase()),
                network_secret: nanoid::nanoid!(32),
            });
            let id = node.id.clone();
            store.put(COL_PROVIDERS, &id, &node).await?;
            Ok(format!("已添加官方节点 **{}**（{}）ID：`{}`。先 `/node test {}` 确认可达。", node.name, node.region, id, id))
        }
        Command::NodeAddHeadscale {
            url,
            api_key,
            name,
            region,
            login_server,
        } => {
            let existing: Vec<Node> = store.list(COL_PROVIDERS, doc! { "name": name.as_str() }).await?;
            if !existing.is_empty() {
                return Err(format!("节点名 **{}** 已存在，换一个名字", name));
            }
            let mut node = Node::new_official(ProviderType::Headscale, name, region);
            node.url = Some(revolt_rooms::headscale::normalize_base(&url)?);
            node.login_server = match login_server {
                Some(u) => Some(revolt_rooms::headscale::normalize_base(&u)?),
                None => None,
            };
            node.secret = Some(crypto::encrypt(&api_key));
            // Verify the key right away so a typo never leaves a dead node behind. The key
            // itself is never echoed back into the DM.
            let health = crate::mesh::probe_provider(&node).await?;
            if health.status == "unreachable" {
                return Err(format!(
                    "Headscale API 不可达，未保存：{}",
                    health.error.unwrap_or_default()
                ));
            }
            node.health = Some(health.clone());
            node.tested_at = Some(now());
            let id = node.id.clone();
            store.put(COL_PROVIDERS, &id, &node).await?;
            let login = node.login_server.clone().unwrap_or_else(|| node.url.clone().unwrap_or_default());
            Ok(format!(
                "已添加 Headscale 实例 **{}**（{}）ID：`{}`，API 已验证（{}）。API key 已加密保存，不会回显。
成员客户端的登录服务器：{}",
                node.name,
                node.region,
                id,
                health.latency_ms.map(|ms| format!("{ms}ms")).unwrap_or_else(|| "ok".into()),
                login
            ))
        }
        Command::NodeList => {
            let nodes: Vec<Node> = store.list(COL_PROVIDERS, doc! {}).await?;
            if nodes.is_empty() {
                return Ok("还没有任何节点。用 /node add 添加官方节点，或让社区用 /node offer 贡献。".into());
            }
            let mut out = String::from("| ID | 类型 | 名字 | 区域 | 状态 | 健康 | 来源 |\n");
            for n in &nodes {
                let health = n
                    .health
                    .as_ref()
                    .map(|h| {
                        match h.latency_ms {
                            Some(ms) => format!("{} {}ms", h.status, ms),
                            None => h.status.clone(),
                        }
                    })
                    .unwrap_or_else(|| "-".into());
                out.push_str(&format!(
                    "| `{}` | {} | {} | {} | {} | {} | {} |\n",
                    n.id,
                    n.kind.as_str(),
                    n.name,
                    n.region,
                    status_label(n.status),
                    health,
                    if n.community { "社区" } else { "官方" }
                ));
            }
            Ok(out)
        }
        Command::NodeShow(id) => {
            let node = fetch_node(store, &id).await?;
            Ok(serde_json::to_string_pretty(&node).map_err(|e| e.to_string())?)
        }
        Command::NodeTest { id, force } => {
            let mut node = fetch_node(store, &id).await?;
            if !registry::is_admin(&by.id) && node.owner.as_deref() != Some(by.id.as_str()) {
                return Err("只能测试自己的节点".into());
            }
            let (health, candidates) = if node.kind == ProviderType::Headscale {
                (crate::mesh::probe_provider(&node).await?, vec![node.url.clone().unwrap_or_default()])
            } else {
                let health = easytier::probe(&node.peers).await;
                // Discovery URLs (txt/srv/http) resolve to real hosts; geo must look at those.
                let mut candidates = Vec::new();
                for peer in &node.peers {
                    match easytier::resolve_candidates(peer).await {
                        Ok(list) => candidates.extend(list),
                        Err(_) => candidates.push(peer.clone()),
                    }
                }
                (health, candidates)
            };
            let geo = geo_for(&candidates).await;
            let reachable = health.status != "unreachable";
            // -f: record the probe but mark as tested even when unreachable (public nodes the
            // api server cannot reach from its own network).
            let mark_tested = reachable || force;
            let line = format!(
                "{} · {} → {} {}{}",
                node.name,
                if node.kind == ProviderType::Headscale { node.url.clone().unwrap_or_default() } else { node.peers.join(", ") },
                health.status,
                health.latency_ms.map(|m| format!(" {m}ms")).unwrap_or_default(),
                geo.as_deref().map(|g| format!(" · IP 归属 {g}")).unwrap_or_default()
            );
            node.health = Some(NodeHealth { geo, ..health });
            if mark_tested {
                node.tested_at = Some(now());
                node.failures = 0;
            }
            store.put(COL_PROVIDERS, &node.id, &node).await?;
            Ok(if reachable {
                format!("{line}\n可达。管理员可用 `/node approve {}` 上线。", node.id)
            } else if force {
                format!("{line}\n不可达（{}），但已按 -f 标记为已测试，可 `/node approve {} -f` 强制上线。", node.health.as_ref().and_then(|h| h.error.clone()).unwrap_or_default(), node.id)
            } else {
                format!("{line}\n不可达：{}", node.health.as_ref().and_then(|h| h.error.clone()).unwrap_or_default())
            })
        }
        Command::NodeApprove { id, force } => {
            let mut node = fetch_node(store, &id).await?;
            if node.tested_at.is_none() && !force {
                return Err("先 /node test 通过再批准；确认要跳过检测就加 -f".into());
            }
            // Anti-tunneling guard: a "cn" node must resolve to China unless forced.
            if let Some(geo) = node.health.as_ref().and_then(|h| h.geo.as_deref()) {
                let looks_cn = geo.contains("China") || geo.contains("中国");
                if node.region == "cn" && !looks_cn && !force {
                    return Err(format!(
                        "IP 归属显示「{geo}」，和声明的区域 cn 不符（防跨境约束）。确认误判请加 -f，或改区域重新登记"
                    ));
                }
            }
            if force {
                node.tested_at = Some(now());
            }
            node.status = NodeStatus::Approved;
            node.failures = 0;
            store.put(COL_PROVIDERS, &node.id, &node).await?;
            notify_owner(db, amqp, &node, &format!("你的社区节点「{}」已通过审核并上线，谢谢！", node.name)).await;
            Ok(format!("节点 **{}** 已批准。", node.name))
        }
        Command::NodeReject { id, reason } => {
            let mut node = fetch_node(store, &id).await?;
            node.status = NodeStatus::Rejected;
            store.put(COL_PROVIDERS, &node.id, &node).await?;
            notify_owner(db, amqp, &node, &format!("你的社区节点「{}」未通过审核{}。", node.name, reason.map(|r| format!("：{r}")).unwrap_or_default())).await;
            Ok("已拒绝。".into())
        }
        Command::NodeDisable(id) => set_status(store, db, amqp, &id, NodeStatus::Disabled).await,
        Command::NodeEnable(id) => set_status(store, db, amqp, &id, NodeStatus::Approved).await,
        Command::NodeRetire(id) => {
            let node = fetch_node(store, &id).await?;
            store.delete(COL_PROVIDERS, &node.id).await?;
            notify_owner(db, amqp, &node, &format!("你的社区节点「{}」已下线。", node.name)).await;
            Ok("已删除节点。".into())
        }
        Command::NodeDefault(id) => {
            let target = fetch_node(store, &id).await?;
            let nodes: Vec<Node> = store.list(COL_PROVIDERS, doc! { "region": target.region.as_str() }).await?;
            for mut n in nodes {
                let want = n.id == target.id;
                if n.is_default != want {
                    n.is_default = want;
                    store.put(COL_PROVIDERS, &n.id, &n).await?;
                }
            }
            Ok(format!("区域 {} 的默认节点现在是 **{}**。", target.region, target.name))
        }
        Command::NodeUpdate { id, peers } => {
            let mut node = fetch_node(store, &id).await?;
            if !registry::is_admin(&by.id) && node.owner.as_deref() != Some(by.id.as_str()) {
                return Err("只能修改自己的节点".into());
            }
            node.peers = peers;
            node.tested_at = None;
            if node.community {
                node.status = NodeStatus::Pending;
            }
            store.put(COL_PROVIDERS, &node.id, &node).await?;
            Ok(format!("节点 **{}** 地址已更新{}。", node.name, if node.community { "，重新进入待审核，请 /node test" } else { "" }))
        }
        Command::RuntimeSet {
            name,
            platform,
            version,
            url,
            sha256,
            kind,
            size,
        } => {
            let key = runtime_key(&name, &platform);
            if let Some(old) = store.get::<RuntimeEntry>(COL_RUNTIMES, &key).await? {
                store
                    .put(
                        COL_RUNTIME_HISTORY,
                        &format!("{key}:{}", ulid::Ulid::new()),
                        &RuntimeHistory { entry: old, replaced_at: now() },
                    )
                    .await?;
            }
            let entry = RuntimeEntry {
                name: name.clone(),
                platform: platform.clone(),
                version,
                url,
                sha256,
                size,
                kind: kind.unwrap_or_else(|| default_kind(&name, &platform)),
                min_version: None,
                updated_by: by.id.clone(),
                updated_at: now(),
            };
            store.put(COL_RUNTIMES, &key, &entry).await?;
            Ok(format!(
                "已记录 **{}** {} {}（sha256 {}…）。",
                entry.name, entry.platform, entry.version, &entry.sha256[..12]
            ))
        }
        Command::RuntimeMin { name, version } => {
            let entries: Vec<RuntimeEntry> = store.list(COL_RUNTIMES, doc! { "name": name.as_str() }).await?;
            if entries.is_empty() {
                return Err(format!("{name} 还没有任何平台条目"));
            }
            for mut e in entries {
                e.min_version = Some(version.clone());
                store.put(COL_RUNTIMES, &runtime_key(&e.name, &e.platform), &e).await?;
            }
            Ok(format!("**{}** 最低版本已设为 {}（所有平台）。", name, version))
        }
        Command::RuntimeList => {
            let entries: Vec<RuntimeEntry> = store.list(COL_RUNTIMES, doc! {}).await?;
            if entries.is_empty() {
                return Ok("运行时清单为空。用 /runtime set 添加。".into());
            }
            let mut out = String::from("| 名称 | 平台 | 版本 | 最低 | 类型 | sha256 |\n");
            for e in &entries {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {}… |\n",
                    e.name, e.platform, e.version, e.min_version.as_deref().unwrap_or("-"), e.kind, &e.sha256[..12]
                ));
            }
            Ok(out)
        }
        Command::RuntimeRollback { name, platform } => {
            let key = runtime_key(&name, &platform);
            let history: Vec<RuntimeHistory> = store.list(COL_RUNTIME_HISTORY, doc! { "entry.name": name.as_str(), "entry.platform": platform.as_str() }).await?;
            let latest = history
                .into_iter()
                .max_by_key(|h| h.replaced_at.clone())
                .ok_or("没有可回滚的历史版本")?;
            store.put(COL_RUNTIMES, &key, &latest.entry).await?;
            Ok(format!("已回滚 **{}** {} 到 {}。", name, platform, latest.entry.version))
        }
    }
}

fn status_label(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Pending => "待审核",
        NodeStatus::Approved => "已上线",
        NodeStatus::Disabled => "已停用",
        NodeStatus::Rejected => "已拒绝",
    }
}

fn runtime_key(name: &str, platform: &str) -> String {
    format!("{name}:{platform}")
}

fn default_kind(name: &str, platform: &str) -> String {
    match (name, platform) {
        ("tailscale", p) if p.starts_with("linux") || p.starts_with("darwin") => "system".into(),
        ("tailscale", _) => "msi".into(),
        (_, _) => "zip".into(),
    }
}

async fn fetch_node(store: &Store, id: &str) -> Result<Node, String> {
    let node = store
        .get::<Node>(COL_PROVIDERS, id)
        .await?
        .ok_or_else(|| format!("找不到节点 {id}"))?;
    Ok(node)
}

async fn set_status(store: &Store, db: &Database, amqp: &AMQP, id: &str, status: NodeStatus) -> Result<String, String> {
    let mut node = fetch_node(store, id).await?;
    node.status = status;
    node.failures = 0;
    store.put(COL_PROVIDERS, &node.id, &node).await?;
    let label = status_label(status);
    notify_owner(db, amqp, &node, &format!("你的社区节点「{}」现在处于：{}。", node.name, label)).await;
    Ok(format!("节点 **{}** → {}。", node.name, label))
}

async fn notify_owner(db: &Database, amqp: &AMQP, node: &Node, text: &str) {
    let Some(owner) = node.owner.as_deref() else { return };
    let Ok(owner) = db.fetch_user(owner).await else { return };
    let Ok(system) = systembot::ensure(db).await else { return };
    let Ok(channel) = systembot::dm_channel(db, &system, &owner).await else { return };
    let _ = systembot::send_text(db, amqp, &system, &channel, text.to_string()).await;
}

/// Best-effort geolocation of a node's first peer (for admins to verify region claims).
async fn geo_for(peers: &[String]) -> Option<String> {
    let host = peers
        .iter()
        .find_map(|p| p.split_once("://").map(|(_, r)| r))?
        .split(['/', ':'])
        .next()?
        .to_string();
    let ip: String = match host.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => tokio::net::lookup_host((host.as_str(), 0u16))
            .await
            .ok()?
            .next()?
            .ip()
            .to_string(),
    };
    let template = std::env::var("E7_GEO_URL").unwrap_or_else(|_| "http://ip-api.com/json/{ip}?fields=status,country,regionName,city".into());
    let url = template.replace("{ip}", &ip);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let value: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
    let country = value.get("country")?.as_str()?.to_string();
    let region = value.get("regionName").and_then(|v| v.as_str()).unwrap_or("");
    let city = value.get("city").and_then(|v| v.as_str()).unwrap_or("");
    Some(format!("{country} {region} {city}").trim().to_string())
}

/// Every 5 minutes: probe approved nodes (EasyTier peers / Headscale API), auto-disable
/// after 3 failures, and do the Headscale housekeeping (stale nodes, ACL re-sync).
pub async fn health_loop(store: Store, db: Database, amqp: AMQP) {
    let mut interval = tokio::time::interval(Duration::from_secs(300));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let nodes: Vec<Node> = match store.list(COL_PROVIDERS, doc! { "status": "approved" }).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        for mut node in nodes {
            let health = match node.kind {
                ProviderType::Headscale => crate::mesh::probe_provider(&node).await.unwrap_or_else(|e| revolt_rooms::model::NodeHealth {
                    status: "unreachable".into(),
                    latency_ms: None,
                    geo: None,
                    checked_at: Some(now()),
                    error: Some(e),
                }),
                ProviderType::Easytier => easytier::probe(&node.peers).await,
            };
            let ok = health.status != "unreachable";
            node.health = Some(health);
            node.failures = if ok { 0 } else { node.failures + 1 };
            let disable = !ok && node.failures >= 3;
            if disable {
                node.status = NodeStatus::Disabled;
            }
            if store.put(COL_PROVIDERS, &node.id, &node).await.is_err() {
                continue;
            }
            if disable {
                log::warn!("e7: node {} disabled after {} failed probes", node.name, node.failures);
                notify_owner(&db, &amqp, &node, &format!("你的社区节点「{}」连续 3 次探测失败，已自动停用。恢复后用 /node update 重新提交。", node.name)).await;
            }
        }
        if let Err(error) = headscale_housekeeping(&store).await {
            log::warn!("e7: headscale housekeeping: {error}");
        }
    }
}

/// Headscale only: re-sync the room isolation ACL per instance and prune stale
/// nodes of active rooms (twins from re-registrations, expired nodes).
async fn headscale_housekeeping(store: &Store) -> Result<(), String> {
    use crate::mesh::{provider_for, MeshChannel};
    let meshes: Vec<MeshChannel> = store
        .list(crate::store::COL_MESH, doc! { "status": "active", "provider": "headscale" })
        .await?;
    let mut synced: Vec<String> = Vec::new();
    for mesh in &meshes {
        // One broken room (retired node, lost network record) must not stop the others.
        let node: Node = match store.get(COL_PROVIDERS, &mesh.node_id).await {
            Ok(Some(node)) => node,
            Ok(None) => {
                log::warn!("e7: headscale housekeeping: mesh {} uses missing node {}", mesh.channel_id, mesh.node_id);
                continue;
            }
            Err(error) => {
                log::warn!("e7: headscale housekeeping: node {}: {error}", mesh.node_id);
                continue;
            }
        };
        if node.kind != ProviderType::Headscale {
            continue;
        }
        let result: Result<(), String> = async {
            let provider = provider_for(&node)?;
            if !synced.contains(&node.id) {
                provider.sync_policy().await?;
                synced.push(node.id.clone());
            }
            let network = store
                .get::<revolt_rooms::model::NetworkHandle>(crate::store::COL_NETWORKS, &mesh.channel_id)
                .await?
                .ok_or_else(|| format!("mesh {} has no network", mesh.channel_id))?;
            provider.reconcile(&network).await
        }
        .await;
        if let Err(error) = result {
            log::warn!("e7: headscale housekeeping: mesh {}: {error}", mesh.channel_id);
        }
    }
    Ok(())
}

/// Manifest for the launcher: all entries of a platform (plus every min_version).
pub async fn runtime_manifest(store: &Store, platform: &str) -> Result<Vec<RuntimeEntry>, String> {
    let platform = if RUNTIME_PLATFORMS.contains(&platform) { platform } else { "linux-x86_64" };
    store.list(COL_RUNTIMES, doc! { "platform": platform }).await
}
