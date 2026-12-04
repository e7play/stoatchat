//! The official @systembot: a bot that lives in DMs only, is added as a
//! friend (auto-accepted) and is the single entry point for platform admin.

use revolt_database::util::idempotency::IdempotencyKey;
use revolt_database::{Bot, BotInformation, Channel, Database, Message, PartialUser, User, AMQP};
use revolt_models::v0::{self, UserBadges};
use revolt_result::{create_error, Result};
use ulid::Ulid;

/// Fixed id so the client and the server can recognise it without a lookup.
pub const SYSTEMBOT_ID: &str = "01K7E7E7E7E7E7E7E7E7E7E7E7";
pub const SYSTEMBOT_USERNAME: &str = "systembot";
pub const SYSTEMBOT_DISPLAY_NAME: &str = "e7 管家";
/// Fixed discriminator so people can add it as "systembot#0001"; the friend
/// request route also ignores the discriminator for this account.
pub const SYSTEMBOT_DISCRIMINATOR: &str = "0001";

pub fn is_system(user: &User) -> bool {
    user.id == SYSTEMBOT_ID
}

/// Create the system bot on first start (idempotent).
pub async fn ensure(db: &Database) -> Result<User> {
    if let Ok(user) = db.fetch_user(SYSTEMBOT_ID).await {
        // Normalise an account created before the discriminator was fixed.
        if user.discriminator != SYSTEMBOT_DISCRIMINATOR {
            db.update_user(
                SYSTEMBOT_ID,
                &PartialUser {
                    discriminator: Some(SYSTEMBOT_DISCRIMINATOR.to_string()),
                    ..Default::default()
                },
                Vec::new(),
            )
            .await?;
        }
        return db.fetch_user(SYSTEMBOT_ID).await;
    }

    let user = User::create(
        db,
        SYSTEMBOT_USERNAME.to_string(),
        Some(SYSTEMBOT_ID.to_string()),
        Some(PartialUser {
            discriminator: Some(SYSTEMBOT_DISCRIMINATOR.to_string()),
            display_name: Some(SYSTEMBOT_DISPLAY_NAME.to_string()),
            badges: Some(UserBadges::System as i32),
            bot: Some(BotInformation {
                owner: SYSTEMBOT_ID.to_string(),
            }),
            ..Default::default()
        }),
    )
    .await?;

    db.insert_bot(&Bot {
        id: SYSTEMBOT_ID.to_string(),
        owner: SYSTEMBOT_ID.to_string(),
        token: nanoid::nanoid!(64),
        ..Default::default()
    })
    .await?;

    log::info!("created @{SYSTEMBOT_USERNAME} ({SYSTEMBOT_ID})");
    Ok(user)
}

/// DM channel between the system bot and a user (created on demand).
pub async fn dm_channel(db: &Database, system: &User, user: &User) -> Result<Channel> {
    Channel::create_dm(db, system, user).await
}

/// Post a plain text message as the system bot.
pub async fn send_text(
    db: &Database,
    amqp: &AMQP,
    system: &User,
    channel: &Channel,
    content: String,
) -> Result<()> {
    let author: v0::User = system.clone().into(db, Some(system)).await;
    Message::create_from_api(
        db,
        Some(amqp),
        channel.clone(),
        v0::DataMessageSend {
            nonce: None,
            content: Some(content),
            attachments: None,
            replies: None,
            embeds: None,
            masquerade: None,
            interactions: None,
            flags: None,
        },
        v0::MessageAuthor::User(&author),
        Some(author.clone()),
        None,
        system.limits().await,
        IdempotencyKey::unchecked_from_string(Ulid::new().to_string()),
        false,
        false,
    )
    .await?;
    Ok(())
}

/// Called when a user became friends with the system bot: greet them.
pub async fn on_friend_added(db: &Database, amqp: &AMQP, user: &User) -> Result<()> {
    let system = ensure(db).await?;
    let channel = dm_channel(db, &system, user).await?;
    send_text(
        db,
        amqp,
        &system,
        &channel,
        "你好，我是 e7 管家。在这里输入 **/** 可以查看命令；目前支持 /help 和 /node status。".to_string(),
    )
    .await
}

/// Execute a command and produce the reply text.
pub async fn handle(
    db: &Database,
    amqp: &AMQP,
    store: &crate::store::Store,
    command: &crate::commands::ApplicationCommand,
    data: &crate::commands::InteractionData,
    requester: &User,
) -> Result<Result<String, String>> {
    // Outer Err = transport failure; inner Err = message to show the user in the DM.
    use revolt_rooms::commands::Command;
    let args = || {
        data.option("args")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let run = |parsed: Command| async move {
        crate::admin::execute(store, db, amqp, parsed, requester).await
    };
    let invalid = |e: String| create_error!(FailedValidation { error: e });

    match command.id {
        "help" => {
            let mut out = String::from("**可用命令**\n");
            for cmd in crate::commands::visible(&requester.id) {
                out.push_str(&format!("/{} — {}\n", cmd.name, cmd.description));
            }
            out.push_str("\n任何人都能用 /node offer udp://ip:11010 --name 名字 --region cn 贡献社区节点；/node list 查看全部节点。");
            Ok(Ok(out))
        }
        "room" => {
            let rooms = crate::rooms::Rooms { store, db, amqp };
            let action = data.option("action").and_then(|v| v.as_str()).unwrap_or("list");
            let views = if action == "public" {
                rooms.public_list().await
            } else {
                rooms.mine(requester).await
            }
            .map_err(invalid)?;
            if views.is_empty() {
                return Ok(Ok(if action == "public" {
                    "还没有公开房间。去网页端「房间 → 创建房间」开一个吧。".into()
                } else {
                    "你还没有加入任何房间。".into()
                }));
            }
            let mut out = String::new();
            for v in views {
                let scope = match &v.room.scope {
                    crate::rooms::Scope::Public => "🌍 公开".to_string(),
                    crate::rooms::Scope::Invite => "🔒 仅邀请".to_string(),
                    crate::rooms::Scope::Server { server, .. } => format!("🖥️ 服务器 {server}"),
                };
                out.push_str(&format!(
                    "• **{}** {} · {} · {} · {}/{} 人 · 节点 {}\n",
                    v.room.name,
                    v.room.id,
                    v.node.kind.as_str(),
                    scope,
                    v.members.len(),
                    v.room.max_members,
                    v.node.name
                ));
            }
            Ok(Ok(out))
        }
        "node" => {
            let action = data.option("action").and_then(|v| v.as_str()).unwrap_or_default();
            let line = if action == "status" { "list".to_string() } else { format!("{action} {}", args()) };
            Ok(match revolt_rooms::commands::parse_node(&line) {
                Ok(parsed) => run(parsed).await,
                Err(usage) => Err(usage),
            })
        }
        "runtime" => {
            let action = data.option("action").and_then(|v| v.as_str()).unwrap_or_default();
            let line = format!("{action} {}", args());
            Ok(match revolt_rooms::commands::parse_runtime(&line) {
                Ok(parsed) => run(parsed).await,
                Err(usage) => Err(usage),
            })
        }
        other => Err(invalid(format!("unknown command {other:?}"))),
    }
}
