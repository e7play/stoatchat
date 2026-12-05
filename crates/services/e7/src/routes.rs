//! HTTP surface: interactions, rooms, runtime manifest. Mounted by delta at "/".

use rocket::serde::json::Json;
use rocket::State;

use revolt_database::util::permissions::DatabasePermissionQuery;
use revolt_database::util::reference::Reference;
use revolt_database::{Channel, Database, User, AMQP};
use revolt_permissions::{calculate_channel_permissions, ChannelPermission};
use revolt_result::{create_error, Result};
use revolt_rooms::model::RuntimeEntry;

use crate::commands::{self, ApplicationCommand, InteractionRequest, InteractionResponse};
use crate::rooms::{CreateRoom, Heartbeat, JoinBody, RoomView};
use crate::store::Store;
use crate::systembot;

fn invalid(error: String) -> revolt_result::Error {
    create_error!(FailedValidation { error })
}

fn store(db: &State<Database>) -> Result<Store> {
    Store::new(db).ok_or_else(|| create_error!(InternalError))
}

// ---------------------------------------------------------------------------
// Interactions

/// Commands available to the caller for a given bot.
/// Only the system bot has commands for now; other bots get an empty list.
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

    // The only command owner is the system bot, and only inside its DM.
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

    let reply = match systembot::handle(db, amqp, &store(db)?, command, &data.data, &user).await? {
        Ok(reply) => reply,
        // Usage / permission problems are answered in the DM, not as an HTTP error.
        Err(problem) => format!("⚠️ {problem}"),
    };
    systembot::send_text(db, amqp, &system, &channel, reply).await?;

    Ok(Json(InteractionResponse {
        kind: 4,
        content: None,
    }))
}

// ---------------------------------------------------------------------------
// Rooms

#[get("/rooms")]
pub async fn my_rooms(db: &State<Database>, amqp: &State<AMQP>, user: User) -> Result<Json<Vec<RoomView>>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.mine(&user).await.map(Json).map_err(invalid)
}

#[get("/rooms/public")]
pub async fn public_rooms(db: &State<Database>, amqp: &State<AMQP>) -> Result<Json<Vec<RoomView>>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.public_list().await.map(Json).map_err(invalid)
}

#[post("/rooms", data = "<data>")]
pub async fn create_room(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    data: Json<CreateRoom>,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.create(&user, data.into_inner()).await.map(Json).map_err(invalid)
}

#[get("/rooms/<target>")]
pub async fn get_room(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.get(&user, target).await.map(Json).map_err(invalid)
}

#[delete("/rooms/<target>")]
pub async fn close_room(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
) -> Result<Json<&'static str>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.close(&user, target).await.map_err(invalid)?;
    Ok(Json("ok"))
}

#[put("/rooms/<target>/members/@me", data = "<data>")]
pub async fn join_room(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
    data: Option<Json<JoinBody>>,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    let code = data.and_then(|d| d.into_inner().code);
    rooms.join(&user, target, code.as_deref()).await.map(Json).map_err(invalid)
}

#[delete("/rooms/<target>/members/@me")]
pub async fn leave_room(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
) -> Result<Json<&'static str>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.leave(&user, target).await.map_err(invalid)?;
    Ok(Json("ok"))
}

#[derive(rocket::serde::Deserialize, Default)]
pub struct InviteBody {
    #[serde(default)]
    pub max_uses: Option<u32>,
}

#[post("/rooms/<target>/invites", data = "<data>")]
pub async fn create_invite(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
    data: Option<Json<InviteBody>>,
) -> Result<Json<crate::rooms::RoomInvite>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    let max_uses = data.and_then(|d| d.into_inner().max_uses);
    rooms.invite(&user, target, max_uses).await.map(Json).map_err(invalid)
}

#[get("/rooms/invite/<code>")]
pub async fn resolve_invite(
    db: &State<Database>,
    amqp: &State<AMQP>,
    _user: User,
    code: &str,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.resolve_invite(code).await.map(Json).map_err(invalid)
}

// PUT so it does not collide with POST /rooms/<target>/invites.
#[put("/rooms/join/<code>")]
pub async fn join_with_code(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    code: &str,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.join_with_code(&user, code).await.map(Json).map_err(invalid)
}

#[derive(rocket::serde::Deserialize)]
pub struct SetIpBody {
    ip: String,
}

#[patch("/rooms/<target>/members/@me", data = "<data>")]
pub async fn set_my_ip(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
    data: Json<SetIpBody>,
) -> Result<Json<RoomView>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.set_my_ip(&user, target, &data.ip).await.map(Json).map_err(invalid)
}

/// What the launcher needs to join the room's network.
#[get("/rooms/<target>/members/@me/join-bundle")]
pub async fn join_bundle(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
) -> Result<Json<revolt_rooms::model::JoinBundle>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.join_bundle(&user, target).await.map(Json).map_err(invalid)
}

#[put("/rooms/<target>/members/@me/heartbeat", data = "<data>")]
pub async fn heartbeat(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: &str,
    data: Json<Heartbeat>,
) -> Result<Json<&'static str>> {
    let store = store(db)?;
    let rooms = crate::rooms::Rooms { store: &store, db, amqp };
    rooms.heartbeat(&user, target, data.into_inner()).await.map_err(invalid)?;
    Ok(Json("ok"))
}

// ---------------------------------------------------------------------------
// Runtime manifest (launcher)

#[get("/e7/runtime/manifest?<platform>")]
pub async fn runtime_manifest(db: &State<Database>, platform: &str) -> Result<Json<Vec<RuntimeEntry>>> {
    let store = store(db)?;
    crate::admin::runtime_manifest(&store, platform).await.map(Json).map_err(invalid)
}

/// Rocket routes to mount at "/".
pub fn routes() -> Vec<rocket::Route> {
    routes![
        list_commands,
        create_interaction,
        my_rooms,
        public_rooms,
        create_room,
        get_room,
        close_room,
        join_room,
        leave_room,
        join_bundle,
        heartbeat,
        create_invite,
        resolve_invite,
        join_with_code,
        set_my_ip,
        runtime_manifest,
    ]
}
