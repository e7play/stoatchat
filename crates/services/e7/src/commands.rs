//! Slash-command registry and interaction payloads (Discord-inspired, minimal).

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

const ROOM: ApplicationCommand = ApplicationCommand {
    id: "room",
    name: "room",
    description: "房间：list 我加入的 / public 公开房间",
    options: &[CommandOption {
        name: "action",
        description: "list / public",
        kind: OptionType::String,
        required: true,
        choices: Some(&["list", "public"]),
    }],
    admin_only: false,
};

/// All commands owned by the system bot.
pub fn all() -> &'static [ApplicationCommand] {
    &[HELP, ROOM, NODE, RUNTIME]
}

/// Instance admins, from the env var `E7_ADMINS` (comma separated user ids).
pub fn is_admin(user_id: &str) -> bool {
    std::env::var("E7_ADMINS")
        .map(|v| v.split(',').any(|id| id.trim() == user_id))
        .unwrap_or(false)
}

/// Commands a user may see in a conversation with the system bot.
pub fn visible(user_id: &str) -> Vec<&'static ApplicationCommand> {
    all()
        .iter()
        .filter(|c| !c.admin_only || is_admin(user_id))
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
