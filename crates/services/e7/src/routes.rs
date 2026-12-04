//! HTTP surface of the interaction framework, mounted by delta at "/".

use rocket::serde::json::Json;
use rocket::State;

use revolt_database::util::permissions::DatabasePermissionQuery;
use revolt_database::util::reference::Reference;
use revolt_database::{Channel, Database, User, AMQP};
use revolt_permissions::{calculate_channel_permissions, ChannelPermission};
use revolt_result::{create_error, Result};

use crate::commands::{self, ApplicationCommand, InteractionRequest, InteractionResponse};
use crate::systembot;

/// Commands available to the caller for a given bot.
/// Only the system bot has commands in IF1; other bots get an empty list.
#[get("/bots/<target>/commands")]
pub async fn list_commands(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
) -> Result<Json<Vec<&'static ApplicationCommand>>> {
    let bot = target.as_bot(db).await?;
    if bot.id != systembot::SYSTEMBOT_ID {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(commands::visible(&user.id)))
}

/// Run an interaction. The response is turned into a normal message so the
/// client only ever sees MessageCreate / MessageUpdate events.
#[post("/channels/<target>/interactions", data = "<data>")]
pub async fn create_interaction(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: Reference<'_>,
    data: Json<InteractionRequest>,
) -> Result<Json<InteractionResponse>> {
    let data = data.into_inner();
    if data.kind != 2 {
        return Err(create_error!(InvalidOperation));
    }

    let channel = target.as_channel(db).await?;
    let mut query = DatabasePermissionQuery::new(db, &user).channel(&channel);
    let permissions = calculate_channel_permissions(&mut query).await;
    permissions.throw_if_lacking_channel_permission(ChannelPermission::SendMessage)?;

    // IF1: the only command owner is the system bot, and only inside its DM.
    let system = systembot::ensure(db).await?;
    let in_system_dm = matches!(
        &channel,
        Channel::DirectMessage { recipients, .. } if recipients.contains(&system.id)
    );
    if !in_system_dm {
        return Err(create_error!(NotFound));
    }

    let key = data
        .data
        .id
        .clone()
        .or_else(|| data.data.name.clone())
        .ok_or_else(|| create_error!(FailedValidation {
            error: "missing command id".to_string()
        }))?;
    let command = commands::find(&key, &user.id).ok_or_else(|| create_error!(NotFound))?;

    let reply = systembot::handle(db, command, &data.data, &user.id).await?;
    systembot::send_text(db, amqp, &system, &channel, reply).await?;

    Ok(Json(InteractionResponse {
        kind: 4,
        content: None,
    }))
}

/// Rocket routes to mount at "/".
pub fn routes() -> Vec<rocket::Route> {
    routes![list_commands, create_interaction]
}
