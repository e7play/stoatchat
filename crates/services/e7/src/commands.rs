//! Slash-command registry and interaction payloads (Discord-inspired, minimal).
//! Also holds the parser of the `/links` command (instance brand + configurable
//! links); `/node` and `/runtime` are parsed in `revolt_rooms::commands`.

use serde::{Deserialize, Serialize};

/// Parameter type of a command option.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OptionType {
    String,
    Integer,
    Boolean,
    User,
    Channel,
}

#[derive(Serialize, Clone)]
pub struct CommandOption {
    pub name: &'static str,
    pub description: &'static str,
    #[serde(rename = "type")]
    pub kind: OptionType,
    #[serde(default)]
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<&'static [&'static str]>,
}

#[derive(Serialize, Clone)]
pub struct ApplicationCommand {
    /// Stable id (same as the name for built-ins)
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    #[serde(default)]
    pub options: &'static [CommandOption],
    /// Only visible / usable by instance admins (see `is_admin`).
    pub admin_only: bool,
}

const HELP: ApplicationCommand = ApplicationCommand {
    id: "help",
    name: "help",
    description: "查看你能用的命令",
    options: &[],
    admin_only: false,
};

const NODE_ACTION: CommandOption = CommandOption {
    name: "action",
    description: "子命令：status / list / offer / test / show / add / approve / reject / disable / enable / update / retire / default",
    kind: OptionType::String,
    required: true,
    choices: Some(&[
        "status", "list", "offer", "test", "show", "add", "approve", "reject", "disable",
        "enable", "update", "retire", "default",
    ]),
};

const NODE_ARGS: CommandOption = CommandOption {
    name: "args",
    description: "其余参数，例如 offer 的 udp://ip:11010 --name 名字 --region cn",
    kind: OptionType::String,
    required: false,
    choices: None,
};

const NODE: ApplicationCommand = ApplicationCommand {
    id: "node",
    name: "node",
    description: "组网节点：查看 / 贡献社区节点 / 管理",
    options: &[NODE_ACTION, NODE_ARGS],
    admin_only: false,
};

/// Same command for non-admins: the picker must not advertise management subcommands they cannot run.
const NODE_ACTION_MEMBER: CommandOption = CommandOption {
    name: "action",
    description: "子命令：status / list / offer",
    kind: OptionType::String,
    required: true,
    choices: Some(&["status", "list", "offer"]),
};
const NODE_MEMBER: ApplicationCommand = ApplicationCommand {
    id: "node",
    name: "node",
    description: "组网节点：查看 / 贡献社区节点",
    options: &[NODE_ACTION_MEMBER, NODE_ARGS],
    admin_only: false,
};

const RUNTIME: ApplicationCommand = ApplicationCommand {
    id: "runtime",
    name: "runtime",
    description: "EasyTier / Tailscale 客户端版本清单",
    options: &[
        CommandOption {
            name: "action",
            description: "set / min / list / rollback",
            kind: OptionType::String,
            required: true,
            choices: Some(&["set", "min", "list", "rollback"]),
        },
        CommandOption {
            name: "args",
            description: "其余参数，例如 set easytier --platform linux-x86_64 --version 2.6.4 --url … --sha256 …",
            kind: OptionType::String,
            required: false,
            choices: None,
        },
    ],
    admin_only: false,
};

const LINKS_ACTION: CommandOption = CommandOption {
    name: "action",
    description: "show / set / clear",
    kind: OptionType::String,
    required: true,
    choices: Some(&["show", "set", "clear"]),
};

const LINKS_ARGS: CommandOption = CommandOption {
    name: "args",
    description: "其余参数，例如 set donate https://… / set operator 名字 / clear donate",
    kind: OptionType::String,
    required: false,
    choices: None,
};

/// Instance brand + configurable links; admins only (see `is_admin`).
const LINKS: ApplicationCommand = ApplicationCommand {
    id: "links",
    name: "links",
    description: "实例品牌与链接：平台名 / 捐赠 / 反馈 / 源码（管理员）",
    options: &[LINKS_ACTION, LINKS_ARGS],
    admin_only: true,
};

/// All commands owned by the system bot.
pub fn all() -> &'static [ApplicationCommand] {
    &[HELP, NODE, RUNTIME, LINKS]
}

/// Instance admins, from the env var `E7_ADMINS` (comma separated user ids).
pub fn is_admin(user_id: &str) -> bool {
    std::env::var("E7_ADMINS")
        .map(|v| v.split(',').any(|id| id.trim() == user_id))
        .unwrap_or(false)
}

/// Commands a user may see in a conversation with the system bot.
pub fn visible(user_id: &str) -> Vec<&'static ApplicationCommand> {
    let admin = is_admin(user_id);
    all()
        .iter()
        .filter(|c| !c.admin_only || admin)
        .map(|c| if !admin && c.id == "node" { &NODE_MEMBER } else { c })
        .collect()
}

/// Look a command up by id or name, honouring admin_only.
pub fn find(id_or_name: &str, user_id: &str) -> Option<&'static ApplicationCommand> {
    visible(user_id)
        .into_iter()
        .find(|c| c.id == id_or_name || c.name == id_or_name)
}

/// Interaction sent by the client. type 2 = application command, 3 = component (IF2).
#[derive(Deserialize, Debug)]
pub struct InteractionRequest {
    #[serde(rename = "type")]
    pub kind: u8,
    pub data: InteractionData,
}

#[derive(Deserialize, Debug, Default)]
pub struct InteractionData {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub options: Vec<InteractionOption>,
}

#[derive(Deserialize, Debug)]
pub struct InteractionOption {
    pub name: String,
    #[serde(default)]
    pub value: serde_json::Value,
}

impl InteractionData {
    pub fn option(&self, name: &str) -> Option<&serde_json::Value> {
        self.options.iter().find(|o| o.name == name).map(|o| &o.value)
    }
}

/// Response to an interaction. The server turns it into a normal message
/// create / edit so clients only ever handle MessageCreate / MessageUpdate.
/// type 4 = send message, 7 = edit message, 5 = deferred.
#[derive(Serialize, Debug)]
pub struct InteractionResponse {
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

// ---------------------------------------------------------------------------
// /links: instance brand + configurable links (admin only)

/// One `/links` sub-command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinksCommand {
    Show,
    Set { key: LinkKey, value: String },
    Clear(LinkKey),
}

/// A configurable entry. The canonical spelling is what `/links show` lists and
/// what `/links set|clear` accepts; a few aliases are tolerated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKey {
    /// Platform name shown on /app (default "E7 Play").
    Brand,
    /// Who receives donations and feedback (default "Dynamic").
    Operator,
    Donate,
    /// Bug reports / general feedback.
    Feedback,
    /// Feature requests.
    FeedbackFeatures,
    /// Source of this instance (its Stoat modifications).
    Source,
    /// Where the upstream credit "Powered by Stoat" points.
    PoweredBy,
    /// Terms of service (login page footer, settings).
    Terms,
    /// Privacy policy (sign-up flow, login page footer, settings).
    Privacy,
    /// Help / support page (login page footer, error messages).
    Support,
    /// Community guidelines (create server / bot dialogs, settings).
    Legal,
    /// Where the instance's own desktop build is downloaded (login page panel).
    Download,
}

impl LinkKey {
    /// Every key in display order.
    pub const ALL: [LinkKey; 12] = [
        LinkKey::Brand,
        LinkKey::Operator,
        LinkKey::Donate,
        LinkKey::Feedback,
        LinkKey::FeedbackFeatures,
        LinkKey::Source,
        LinkKey::PoweredBy,
        LinkKey::Terms,
        LinkKey::Privacy,
        LinkKey::Support,
        LinkKey::Legal,
        LinkKey::Download,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace('_', "-");
        Some(match s.as_str() {
            "brand" | "name" => LinkKey::Brand,
            "operator" => LinkKey::Operator,
            "donate" => LinkKey::Donate,
            "feedback" => LinkKey::Feedback,
            "feedback-features" | "features" => LinkKey::FeedbackFeatures,
            "source" | "source-code" => LinkKey::Source,
            "powered-by" => LinkKey::PoweredBy,
            "terms" | "tos" | "terms-of-service" => LinkKey::Terms,
            "privacy" => LinkKey::Privacy,
            "support" | "help" => LinkKey::Support,
            "legal" | "guidelines" | "rules" | "community-guidelines" => LinkKey::Legal,
            "download" | "desktop" | "desktop-download" => LinkKey::Download,
            _ => return None,
        })
    }

    /// Canonical key as stored in the document and shown by `/links show`.
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkKey::Brand => "brand",
            LinkKey::Operator => "operator",
            LinkKey::Donate => "donate",
            LinkKey::Feedback => "feedback",
            LinkKey::FeedbackFeatures => "feedback-features",
            LinkKey::Source => "source",
            LinkKey::PoweredBy => "powered-by",
            LinkKey::Terms => "terms",
            LinkKey::Privacy => "privacy",
            LinkKey::Support => "support",
            LinkKey::Legal => "legal",
            LinkKey::Download => "download",
        }
    }

    /// Keys that hold a display name rather than a URL.
    pub fn is_name(&self) -> bool {
        matches!(self, LinkKey::Brand | LinkKey::Operator)
    }

    /// Human label for the table.
    pub fn label(&self) -> &'static str {
        match self {
            LinkKey::Brand => "平台名（/app 显示）",
            LinkKey::Operator => "捐赠 / 反馈对象",
            LinkKey::Donate => "捐赠页",
            LinkKey::Feedback => "问题反馈",
            LinkKey::FeedbackFeatures => "功能建议",
            LinkKey::Source => "本实例源码",
            LinkKey::PoweredBy => "Powered by 链接",
            LinkKey::Terms => "服务条款",
            LinkKey::Privacy => "隐私政策",
            LinkKey::Support => "帮助 / 支持",
            LinkKey::Legal => "社区准则",
            LinkKey::Download => "桌面端下载页",
        }
    }
}

/// Parse the text after "/links ":
///   show                          current table
///   set <key> <url|name>          brand / operator take a name, the rest an http(s) url
///   clear <key>                   back to the default (unset)
pub fn parse_links(rest: &str) -> Result<LinksCommand, String> {
    let args = revolt_rooms::commands::parse_args(rest.trim().trim_start_matches('/'));
    let mut positionals = args.positionals;
    let action = positionals
        .first()
        .ok_or_else(links_usage)?
        .to_ascii_lowercase();
    let positional = positionals.split_off(1);
    let keys = || LinkKey::ALL.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(" ");
    let key = || {
        let given = positional
            .first()
            .ok_or_else(|| format!("缺少键，可选：{}", keys()))?;
        LinkKey::parse(given).ok_or_else(|| format!("未知键 {given}，可选：{}", keys()))
    };
    match action.as_str() {
        "show" | "list" => Ok(LinksCommand::Show),
        "set" => {
            let key = key()?;
            let value = positional[1..].join(" ");
            let value = if key.is_name() { plain_name(&value)? } else { http_url(&value)? };
            Ok(LinksCommand::Set { key, value })
        }
        "clear" | "reset" => Ok(LinksCommand::Clear(key()?)),
        _ => Err(links_usage()),
    }
}

/// Absolute http(s) URL: the client opens these in new tabs, nothing else is allowed.
pub fn http_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .ok_or_else(|| format!("必须是 http(s) 链接：{value}"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let bad = value.len() > 512
        || host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@');
    if bad {
        return Err(format!("链接格式不对（要带主机名，例如 https://example.com）：{value}"));
    }
    Ok(value.to_string())
}

/// Brand / operator display name: 1..=40 characters on a single line.
pub fn plain_name(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("缺少名字".into());
    }
    if value.chars().count() > 40 {
        return Err(format!("名字太长（最多 40 个字符）：{value}"));
    }
    if value.chars().any(char::is_control) {
        return Err("名字只能有一行".into());
    }
    Ok(value.to_string())
}

pub fn links_usage() -> String {
    "/links set brand <平台名>                  /app 显示的平台名（默认 E7 Play）\n\
     /links set operator <名字>                 捐赠 / 反馈对象（默认 Dynamic）\n\
     /links set donate <url>                    捐赠页\n\
     /links set feedback <url>                  问题反馈\n\
     /links set feedback-features <url>         功能建议\n\
     /links set source <url>                    本实例源码\n\
     /links set powered-by <url>                Powered by 链接（默认 https://github.com/stoatchat）\n\
     /links set terms <url>                     服务条款（登录页 / 设置）\n\
     /links set privacy <url>                   隐私政策（注册页 / 登录页 / 设置）\n\
     /links set support <url>                   帮助 / 支持页（登录页 / 错误提示）\n\
     /links set legal <url>                     社区准则（建服务器 / 建 bot 弹窗）\n\
     /links set download <url>                  本实例桌面端下载页（登录页侧栏）\n\
     未设置的链接在客户端隐藏；/links clear <键> | /links show   恢复默认 / 查看当前"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links_show_set_clear() {
        assert_eq!(parse_links("show").unwrap(), LinksCommand::Show);
        assert_eq!(parse_links("set donate https://aod.bdao.top/").unwrap(), LinksCommand::Set { key: LinkKey::Donate, value: "https://aod.bdao.top/".into() });
        assert_eq!(parse_links("set feedback-features https://github.com/x/y/issues").unwrap(), LinksCommand::Set { key: LinkKey::FeedbackFeatures, value: "https://github.com/x/y/issues".into() });
        assert_eq!(parse_links("set source http://git.example/e7/stoat").unwrap(), LinksCommand::Set { key: LinkKey::Source, value: "http://git.example/e7/stoat".into() });
        // names may contain spaces: everything after the key is the value
        assert_eq!(parse_links("set brand E7 Play").unwrap(), LinksCommand::Set { key: LinkKey::Brand, value: "E7 Play".into() });
        assert_eq!(parse_links("set operator Dynamic").unwrap(), LinksCommand::Set { key: LinkKey::Operator, value: "Dynamic".into() });
        assert_eq!(parse_links("clear donate").unwrap(), LinksCommand::Clear(LinkKey::Donate));
        // aliases and case
        assert_eq!(parse_links("clear FEEDBACK_FEATURES").unwrap(), LinksCommand::Clear(LinkKey::FeedbackFeatures));
        assert_eq!(parse_links("set features https://x.y").unwrap(), LinksCommand::Set { key: LinkKey::FeedbackFeatures, value: "https://x.y".into() });
        assert_eq!(parse_links("set powered_by https://stoat.example").unwrap(), LinksCommand::Set { key: LinkKey::PoweredBy, value: "https://stoat.example".into() });
        assert!(matches!(parse_links("list").unwrap(), LinksCommand::Show));
        assert_eq!(parse_links("set terms https://e7.example/terms").unwrap(), LinksCommand::Set { key: LinkKey::Terms, value: "https://e7.example/terms".into() });
        assert_eq!(parse_links("set tos https://e7.example/tos").unwrap(), LinksCommand::Set { key: LinkKey::Terms, value: "https://e7.example/tos".into() });
        assert_eq!(parse_links("set privacy https://e7.example/privacy").unwrap(), LinksCommand::Set { key: LinkKey::Privacy, value: "https://e7.example/privacy".into() });
        assert_eq!(parse_links("set help https://e7.example/help").unwrap(), LinksCommand::Set { key: LinkKey::Support, value: "https://e7.example/help".into() });
        assert_eq!(parse_links("set guidelines https://e7.example/rules").unwrap(), LinksCommand::Set { key: LinkKey::Legal, value: "https://e7.example/rules".into() });
        assert_eq!(parse_links("set download https://e7.example/download").unwrap(), LinksCommand::Set { key: LinkKey::Download, value: "https://e7.example/download".into() });
        assert_eq!(parse_links("clear LEGAL").unwrap(), LinksCommand::Clear(LinkKey::Legal));
        assert!(parse_links("set privacy javascript:alert(1)").is_err(), "legal links are http(s) only too");
    }

    #[test]
    fn links_rejects_bad_input() {
        assert!(parse_links("").is_err());
        assert!(parse_links("frobnicate").is_err());
        assert!(parse_links("set").is_err());
        assert!(parse_links("set donate").is_err(), "value required");
        assert!(parse_links("set donate ftp://x").is_err(), "http(s) only");
        assert!(parse_links("set donate javascript:alert(1)").is_err());
        assert!(parse_links("set donate https://").is_err(), "host required");
        assert!(parse_links("set donate https://a b").is_err());
        assert!(parse_links("set donate https://good.example@evil.example").is_err(), "no userinfo tricks");
        assert!(parse_links("set brand").is_err());
        assert!(parse_links(&format!("set brand {}", "x".repeat(41))).is_err(), "max 40 chars");
        assert!(plain_name(&"字".repeat(40)).is_ok(), "40 chars are fine");
        assert!(parse_links("set nonsense v").is_err(), "unknown key");
        assert!(parse_links("clear nonsense").is_err());
        assert!(parse_links("show extra").is_ok(), "show ignores the rest");
        for key in LinkKey::ALL {
            assert_eq!(LinkKey::parse(key.as_str()), Some(key), "canonical key parses");
        }
        assert!(links_usage().contains("set operator"));
    }
}