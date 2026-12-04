//! Text parsing for the /node and /runtime commands. Pure functions; the
//! system bot (revolt-e7) executes them against the database.

use crate::model::{runtime_url_allowed, ProviderType, RUNTIME_PLATFORMS};

const REGIONS: &[&str] = &["cn", "intl"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Any user: propose a community relay node.
    NodeOffer {
        peers: Vec<String>,
        name: String,
        region: String,
        bandwidth: Option<String>,
    },
    /// Admin: add an official EasyTier node.
    NodeAddEasyTier {
        peers: Vec<String>,
        name: String,
        region: String,
        pool: Option<String>,
    },
    /// Admin: add a Headscale instance.
    NodeAddHeadscale {
        url: String,
        api_key: String,
        name: String,
        region: String,
    },
    NodeList,
    NodeShow(String),
    NodeTest { id: String, force: bool },
    NodeApprove { id: String, force: bool },
    NodeReject { id: String, reason: Option<String> },
    NodeDisable(String),
    NodeEnable(String),
    NodeUpdate { id: String, peers: Vec<String> },
    NodeRetire(String),
    NodeDefault(String),
    RuntimeSet {
        name: String,
        platform: String,
        version: String,
        url: String,
        sha256: String,
        kind: Option<String>,
        size: Option<u64>,
    },
    RuntimeMin { name: String, version: String },
    RuntimeList,
    RuntimeRollback { name: String, platform: String },
}

/// Parsed command line: positionals plus --flag value pairs.
pub struct Args {
    pub positionals: Vec<String>,
    pub flags: Vec<(String, String)>,
}

impl Args {
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

pub fn parse_args(text: &str) -> Args {
    let mut positionals = Vec::new();
    let mut flags = Vec::new();
    let mut pending: Option<String> = None;
    for token in text.split_whitespace() {
        if token == "-f" || token == "--force" {
            flags.push(("force".to_string(), "true".to_string()));
        } else if let Some(name) = token.strip_prefix("--") {
            if let Some(previous) = pending.take() {
                flags.push((previous, String::new()));
            }
            pending = Some(name.to_string());
        } else if let Some(name) = pending.take() {
            flags.push((name, token.to_string()));
        } else {
            positionals.push(token.to_string());
        }
    }
    if let Some(name) = pending {
        flags.push((name, String::new()));
    }
    Args { positionals, flags }
}

fn region(s: &str) -> Result<String, String> {
    let s = s.to_ascii_lowercase();
    if REGIONS.contains(&s.as_str()) {
        Ok(s)
    } else {
        Err(format!("region must be one of {REGIONS:?}"))
    }
}

fn peers(positionals: &[String]) -> Result<Vec<String>, String> {
    let mut peers = Vec::new();
    for p in positionals {
        if p.contains("://") {
            peers.push(p.clone());
        }
    }
    if peers.is_empty() {
        return Err("give at least one peer address, e.g. udp://1.2.3.4:11010".into());
    }
    Ok(peers)
}

/// Parse the text after "/node ".
pub fn parse_node(rest: &str) -> Result<Command, String> {
    let args = parse_args(rest.trim().trim_start_matches('/'));
    let mut positionals = args.positionals.clone();
    let action = positionals
        .first()
        .ok_or_else(|| node_usage())?
        .to_ascii_lowercase();
    let positional = positionals.split_off(1);
    let id = || {
        positional
            .first()
            .cloned()
            .ok_or_else(|| "missing node id".to_string())
    };
    let name = || {
        args.flag("name")
            .map(|s| s.to_string())
            .ok_or_else(|| "missing --name".to_string())
    };
    match action.as_str() {
        "offer" => Ok(Command::NodeOffer {
            peers: peers(&positional)?,
            name: name()?,
            region: region(args.flag("region").ok_or("missing --region")?)?,
            bandwidth: args.flag("bandwidth").map(|s| s.to_string()),
        }),
        "add" => {
            let kind = ProviderType::parse(
                positional
                    .first()
                    .ok_or_else(|| "usage: /node add <easytier|headscale> ...".to_string())?,
            )
            .ok_or("unknown provider; use easytier or headscale")?;
            match kind {
                ProviderType::Easytier => Ok(Command::NodeAddEasyTier {
                    peers: peers(&positional[1..])?,
                    name: name()?,
                    region: region(args.flag("region").ok_or("missing --region")?)?,
                    pool: args.flag("pool").map(|s| s.to_string()),
                }),
                ProviderType::Headscale => {
                    let url = positional
                        .get(1)
                        .cloned()
                        .ok_or("usage: /node add headscale https://hs.example.com --api-key ...")?;
                    Ok(Command::NodeAddHeadscale {
                        url,
                        api_key: args
                            .flag("api-key")
                            .ok_or("missing --api-key")?
                            .to_string(),
                        name: name()?,
                        region: region(args.flag("region").ok_or("missing --region")?)?,
                    })
                }
            }
        }
        "list" => Ok(Command::NodeList),
        "show" => Ok(Command::NodeShow(id()?)),
        "test" => Ok(Command::NodeTest { id: id()?, force: args.flag("force").is_some() }),
        "approve" => Ok(Command::NodeApprove { id: id()?, force: args.flag("force").is_some() }),
        "reject" => Ok(Command::NodeReject {
            id: id()?,
            reason: if positional.len() > 1 {
                Some(positional[1..].join(" "))
            } else {
                None
            },
        }),
        "disable" => Ok(Command::NodeDisable(id()?)),
        "enable" => Ok(Command::NodeEnable(id()?)),
        "update" => Ok(Command::NodeUpdate {
            id: id()?,
            peers: peers(&positional[1..])?,
        }),
        "retire" => Ok(Command::NodeRetire(id()?)),
        "default" => Ok(Command::NodeDefault(id()?)),
        _ => Err(node_usage()),
    }
}

/// Parse the text after "/runtime ".
pub fn parse_runtime(rest: &str) -> Result<Command, String> {
    let args = parse_args(rest.trim().trim_start_matches('/'));
    let mut positionals = args.positionals.clone();
    let action = positionals
        .first()
        .ok_or_else(|| runtime_usage())?
        .to_ascii_lowercase();
    let positional = positionals.split_off(1);
    match action.as_str() {
        "set" => {
            let name = positional
                .first()
                .cloned()
                .ok_or("usage: /runtime set <easytier|tailscale> --platform ... --version ... --url ... --sha256 ...")?;
            if name != "easytier" && name != "tailscale" {
                return Err("runtime name must be easytier or tailscale".into());
            }
            let platform = args.flag("platform").ok_or("missing --platform")?.to_string();
            if !RUNTIME_PLATFORMS.contains(&platform.as_str()) {
                return Err(format!("platform must be one of {RUNTIME_PLATFORMS:?}"));
            }
            let url = args.flag("url").ok_or("missing --url")?.to_string();
            if !runtime_url_allowed(&url) {
                return Err("url is not on the download allowlist (EasyTier GitHub releases, pkgs.tailscale.com, tailscale.com)".into());
            }
            let sha256 = args
                .flag("sha256")
                .ok_or("missing --sha256")?
                .trim()
                .trim_start_matches("sha256:")
                .trim_start_matches("SHA256:")
                .to_string();
            if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("--sha256 must be 64 hex characters".into());
            }
            let size = match args.flag("size") {
                Some(s) => Some(s.parse::<u64>().map_err(|_| "bad --size".to_string())?),
                None => None,
            };
            let kind = args.flag("kind").map(|s| s.to_string());
            Ok(Command::RuntimeSet {
                name,
                platform,
                version: args.flag("version").ok_or("missing --version")?.to_string(),
                url,
                sha256: sha256.to_ascii_lowercase(),
                kind,
                size,
            })
        }
        "min" => Ok(Command::RuntimeMin {
            name: positional.first().cloned().ok_or("usage: /runtime min <easytier|tailscale> <version>")?,
            version: positional.get(1).cloned().ok_or("missing version")?,
        }),
        "list" => Ok(Command::RuntimeList),
        "rollback" => Ok(Command::RuntimeRollback {
            name: positional.first().cloned().ok_or("usage: /runtime rollback <easytier|tailscale> --platform ...")?,
            platform: args.flag("platform").ok_or("missing --platform")?.to_string(),
        }),
        _ => Err(runtime_usage()),
    }
}

pub fn node_usage() -> String {
    "/node offer <udp://ip:11010> [--name ...] [--region cn|intl] [--bandwidth 100M]   提供社区节点（任何人）\n\
     /node add easytier <udp://...> [--pool 10.127.0.0/16] --name ... --region ...        官方节点\n\
     /node add headscale https://... --api-key ... --name ... --region ...               Headscale 实例\n\
     /node list | /node show <id> | /node test <id> | /node approve <id> | /node reject <id> [原因]\n\
     /node disable <id> | /node enable <id> | /node update <id> <addr...> | /node retire <id> | /node default <id>"
        .to_string()
}

pub fn runtime_usage() -> String {
    "/runtime set <easytier|tailscale> --platform <p> --version <v> --url <官方地址> --sha256 <64hex> [--kind zip|msi|system] [--size n]\n\
     /runtime min <easytier|tailscale> <version>      低于此版本禁止入网\n\
     /runtime list | /runtime rollback <name> --platform <p>"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offer_and_flags() {
        let c = parse_node("offer udp://1.2.3.4:11010 tcp://1.2.3.4:11011 --name 华南A --region CN --bandwidth 100M").unwrap();
        assert_eq!(
            c,
            Command::NodeOffer {
                peers: vec!["udp://1.2.3.4:11010".into(), "tcp://1.2.3.4:11011".into()],
                name: "华南A".into(),
                region: "cn".into(),
                bandwidth: Some("100M".into()),
            }
        );
        assert!(parse_node("offer udp://1.2.3.4:11010 --name x").is_err(), "region required");
        assert!(parse_node("offer 1.2.3.4:11010 --name x --region cn").is_err(), "needs scheme");
        assert!(matches!(parse_node("approve 01ABC -f").unwrap(), Command::NodeApprove { force: true, .. }));
        assert!(matches!(parse_node("test 01ABC --force").unwrap(), Command::NodeTest { force: true, .. }));
    }

    #[test]
    fn parses_runtime_with_validation() {
        let ok = parse_runtime("set easytier --platform linux-x86_64 --version 2.6.4 --url https://github.com/EasyTier/EasyTier/releases/download/v2.6.4/e.zip --sha256 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef --kind zip").unwrap();
        assert!(matches!(ok, Command::RuntimeSet { ref platform, .. } if platform == "linux-x86_64"));
        assert!(parse_runtime("set easytier --platform win32-x64 --version 1 --url https://evil.example/a.zip --sha256 0000000000000000000000000000000000000000000000000000000000000000").is_err(), "allowlist");
        assert!(parse_runtime("set easytier --platform win32-x64 --version 1 --url https://pkgs.tailscale.com/x --sha256 abc").is_err(), "sha length");
    }
}
