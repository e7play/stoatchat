//! The official @systembot: a bot that lives in DMs only, is added as a
//! friend (auto-accepted) and is the single entry point for platform admin.

use mongodb::bson::doc;
use revolt_database::util::idempotency::IdempotencyKey;
use revolt_database::{Bot, BotInformation, Channel, Database, Message, PartialUser, User, AMQP};
use revolt_models::v0::{self, UserBadges};
use revolt_result::{create_error, Result};
use ulid::Ulid;

use crate::store::Store;

/// @systembot lives on upstream's system account (fe9dc288 "codify system user"): one
/// identity for system messages, platform DMs and our admin commands, and the permission
/// logic already treats it as privileged.
pub const SYSTEMBOT_ID: &str = v0::SYSTEM_USER_ID;
/// Where @systembot lived before that (our own fixed id). Renamed to free the username;
/// kept so the old DMs stay readable.
pub const LEGACY_SYSTEMBOT_ID: &str = "01K7E7E7E7E7E7E7E7E7E7E7E7";
pub const SYSTEMBOT_USERNAME: &str = "systembot";
pub const SYSTEMBOT_DISPLAY_NAME: &str = "e7 管家";
/// Fixed discriminator so people can add it as "systembot#0001"; the friend
/// request route also ignores the discriminator for this account.
pub const SYSTEMBOT_DISCRIMINATOR: &str = "0001";

pub fn is_system(user: &User) -> bool {
    user.id == SYSTEMBOT_ID
}

/// Make sure @systembot exists and is branded as ours (idempotent).
///
/// Upstream creates its system account lazily as "Stoat" — we brand it instead of
/// creating our own, so there is one system identity per instance.
pub async fn ensure(db: &Database) -> Result<User> {
    // Our pre-migration account still holds the username: free it, keep the history.
    if let Ok(legacy) = db.fetch_user(LEGACY_SYSTEMBOT_ID).await {
        if legacy.username == SYSTEMBOT_USERNAME {
            db.update_user(
                LEGACY_SYSTEMBOT_ID,
                &PartialUser {
                    username: Some("systembot-legacy".to_string()),
                    display_name: Some("e7 管家（旧账号，已停用）".to_string()),
                    ..Default::default()
                },
                Vec::new(),
            )
            .await?;
            log::info!("e7: renamed the legacy @systembot account ({LEGACY_SYSTEMBOT_ID}) to @systembot-legacy");
        }
    }

    let user = User::fetch_or_create_system(db).await?;
    if user.username != SYSTEMBOT_USERNAME
        || user.discriminator != SYSTEMBOT_DISCRIMINATOR
        || user.display_name.as_deref() != Some(SYSTEMBOT_DISPLAY_NAME)
        || user.badges != Some(UserBadges::System as i32)
        || user.bot.is_none()
    {
        db.update_user(
            SYSTEMBOT_ID,
            &PartialUser {
                username: Some(SYSTEMBOT_USERNAME.to_string()),
                discriminator: Some(SYSTEMBOT_DISCRIMINATOR.to_string()),
                display_name: Some(SYSTEMBOT_DISPLAY_NAME.to_string()),
                badges: Some(UserBadges::System as i32),
                bot: Some(BotInformation {
                    owner: SYSTEMBOT_ID.to_string(),
                }),
                ..Default::default()
            },
            Vec::new(),
        )
        .await?;
    }
    // The bot record is what /bots/:id/commands and the client's bot UI key on.
    if db.fetch_bot(SYSTEMBOT_ID).await.is_err() {
        db.insert_bot(&Bot {
            id: SYSTEMBOT_ID.to_string(),
            owner: SYSTEMBOT_ID.to_string(),
            token: nanoid::nanoid!(64),
            ..Default::default()
        })
        .await?;
    }
    db.fetch_user(SYSTEMBOT_ID).await
}

/// One-time move from the legacy account: everyone who had it as a friend gets a DM from
/// the new @systembot asking them to add it again (their old DM stays readable under
/// @systembot-legacy). Recorded in our settings collection so it runs once per instance.
pub async fn migrate_legacy(store: &Store, db: &Database, amqp: &AMQP) {
    const FLAG: &str = "systembot_legacy_notified";
    match store.get::<serde_json::Value>(crate::store::COL_SETTINGS, FLAG).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(error) => return log::warn!("e7: systembot migration flag: {error}"),
    }
    let friends: Vec<mongodb::bson::Document> = store
        .list(
            "users",
            doc! { "relations": { "$elemMatch": { "_id": LEGACY_SYSTEMBOT_ID, "status": "Friend" } } },
        )
        .await
        .unwrap_or_default();
    let mut told = 0;
    for user in &friends {
        let Some(id) = user.get_str("_id").ok() else { continue };
        if id == SYSTEMBOT_ID || id == LEGACY_SYSTEMBOT_ID {
            continue;
        }
        notify(
            db,
            amqp,
            id,
            "e7 管家已迁移到新的系统账号。请重新添加好友 **systembot** 继续使用管理命令；之前的聊天记录保留在 @systembot-legacy 下。".to_string(),
        )
        .await;
        told += 1;
    }
    let _ = store
        .put(crate::store::COL_SETTINGS, FLAG, &serde_json::json!({ "at": revolt_rooms::model::now(), "told": told }))
        .await;
    log::info!("e7: systembot migration: told {told} friend(s) of the legacy account");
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

/// Best-effort direct message from the system bot (nothing happens when the user is gone).
pub async fn notify(db: &Database, amqp: &AMQP, user_id: &str, text: String) {
    let Ok(user) = db.fetch_user(user_id).await else { return };
    let Ok(system) = ensure(db).await else { return };
    let Ok(channel) = dm_channel(db, &system, &user).await else { return };
    let _ = send_text(db, amqp, &system, &channel, text).await;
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
            if crate::commands::is_admin(&requester.id) {
                out.push_str("\n管理员：/links 配置实例品牌名与捐赠 / 反馈 / 源码链接，/runtime 管理客户端运行时。");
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
        "links" => {
            let action = data.option("action").and_then(|v| v.as_str()).unwrap_or_default();
            let line = format!("{action} {}", args());
            Ok(match crate::commands::parse_links(&line) {
                Ok(parsed) => crate::config::apply(store, &parsed, requester).await,
                Err(usage) => Err(usage),
            })
        }
        other => Err(invalid(format!("unknown command {other:?}"))),
    }
}
