//! HTTP surface: interactions, channel mesh, runtime manifest. Mounted by delta at "/".

use rocket::serde::json::Json;
use rocket::State;

use revolt_database::util::permissions::DatabasePermissionQuery;
use revolt_database::util::reference::Reference;
use revolt_database::{Channel, Database, User, AMQP};
use revolt_permissions::{calculate_channel_permissions, ChannelPermission};
use revolt_result::{create_error, Result};
use revolt_rooms::model::{JoinBundle, RuntimeEntry};

use crate::commands::{self, ApplicationCommand, InteractionRequest, InteractionResponse};
use crate::mesh::{Heartbeat, MeshError, MeshInfo};
use crate::store::Store;
use crate::systembot;

fn invalid(error: String) -> revolt_result::Error {
    create_error!(FailedValidation { error })
}

/// For the calls a connected client keeps making (bundle / heartbeat): being refused at the
/// route — no ViewChannel on this channel any more — means the same as being gone from the
/// server, so it gets the same typed answer and the client disconnects.
async fn channel_for_session(
    db: &State<Database>,
    user: &User,
    target: Reference<'_>,
) -> Result<Channel> {
    channel_with_permission(db, user, target, ChannelPermission::ViewChannel)
        .await
        .map_err(|error| match error.error_type {
            revolt_result::ErrorType::MissingPermission { .. } => create_error!(NotServerMember),
            _ => error,
        })
}

/// Mesh service errors keep their type (the client acts on `type`, see revolt_result).
fn mesh_error(error: MeshError) -> revolt_result::Error {
    error.into()
}

fn store(db: &State<Database>) -> Result<Store> {
    Store::new(db).ok_or_else(|| create_error!(InternalError))
}

async fn channel_with_permission(
    db: &State<Database>,
    user: &User,
    target: Reference<'_>,
    permission: ChannelPermission,
) -> Result<Channel> {
    let channel = target.as_channel(db).await?;
    let mut query = DatabasePermissionQuery::new(db, user).channel(&channel);
    let permissions = calculate_channel_permissions(&mut query).await;
    permissions.throw_if_lacking_channel_permission(permission)?;
    Ok(channel)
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
// Channel mesh

#[derive(rocket::serde::Deserialize)]
pub struct EnableMeshBody {
    /// easytier | headscale
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_region")]
    pub region: String,
    /// Optional: pin a specific node
    #[serde(default)]
    pub node_id: Option<String>,
}

fn default_provider() -> String {
    "easytier".into()
}

fn default_region() -> String {
    std::env::var("E7_DEFAULT_REGION").unwrap_or_else(|_| "cn".into())
}

fn server_channel_id(channel: &Channel) -> Result<&str> {
    match channel {
        Channel::TextChannel { id, .. } => Ok(id),
        _ => Err(create_error!(FailedValidation {
            error: "只有服务器频道能开启组网".to_string()
        })),
    }
}

/// Enable networking on a channel (ManageChannel required).
#[put("/channels/<target>/mesh", data = "<data>")]
pub async fn enable_mesh(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
    data: Json<EnableMeshBody>,
) -> Result<Json<MeshInfo>> {
    let body = data.into_inner();
    let provider = match body.provider.as_str() {
        "easytier" => revolt_rooms::model::ProviderType::Easytier,
        // "tailscale" names the client; the backend is our Headscale control plane.
        "headscale" | "tailscale" => revolt_rooms::model::ProviderType::Headscale,
        other => {
            return Err(create_error!(FailedValidation {
                error: format!("未知后端 {other}（可选 easytier / headscale）")
            }))
        }
    };
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ManageChannel).await?;
    let server = match &channel {
        Channel::TextChannel { server, .. } => server.clone(),
        _ => return Err(create_error!(FailedValidation { error: "只有服务器频道能开启组网".to_string() })),
    };
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.enable(&user, &server, server_channel_id(&channel)?, provider, body.region, body.node_id)
        .await
        .map(Json)
        .map_err(invalid)
}

/// Approved relay nodes, for the channel-creation picker.
#[get("/e7/nodes")]
pub async fn list_nodes(db: &State<Database>) -> Result<Json<Vec<crate::mesh::NodeSummary>>> {
    crate::mesh::list_nodes(&store(db)?).await.map(Json).map_err(invalid)
}

/// Instance brand + configurable links for /app and the settings (public, no
/// auth). Always answers, with the defaults, even when the database hiccups.
#[get("/e7/config")]
pub async fn instance_config(db: &State<Database>) -> Json<crate::config::PublicConfig> {
    let config = match Store::new(db) {
        Some(store) => crate::config::load(&store).await.unwrap_or_else(|error| {
            log::warn!("e7: config: {error}");
            Default::default()
        }),
        None => Default::default(),
    };
    Json(config.public())
}

/// Disable networking on a channel (server owner or admin; checked inside).
#[delete("/channels/<target>/mesh")]
pub async fn disable_mesh(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
) -> Result<Json<&'static str>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ManageChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.disable(&user, server_channel_id(&channel)?)
        .await
        .map_err(invalid)?;
    Ok(Json("ok"))
}

/// Mesh info + member states for a channel (ViewChannel required).
/// Channels without mesh return 200 with status "disabled".
#[get("/channels/<target>/mesh")]
pub async fn mesh_info(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
) -> Result<Json<MeshInfo>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ViewChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.info_or_disabled(&user, server_channel_id(&channel)?)
        .await
        .map(Json)
        .map_err(invalid)
}

/// Join bundle for the caller; assigns a free address on first use.
/// Requires confirm=true: the client must show the safety notice and get an explicit click first.
/// (The api wrapper drops query params on unknown GET routes, so the confirmed call is a PUT.)
#[derive(rocket::serde::Deserialize)]
pub struct ConfirmBody {
    #[serde(default)]
    pub confirm: bool,
}

#[get("/channels/<target>/mesh/bundle?<confirm>")]
pub async fn mesh_bundle(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
    confirm: Option<bool>,
) -> Result<Json<JoinBundle>> {
    let channel = channel_for_session(db, &user, target).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.join_bundle(&user, server_channel_id(&channel)?, confirm.unwrap_or(false))
        .await
        .map(Json)
        .map_err(mesh_error)
}

#[put("/channels/<target>/mesh/bundle", data = "<data>")]
pub async fn mesh_bundle_confirmed(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
    data: Json<ConfirmBody>,
) -> Result<Json<JoinBundle>> {
    let channel = channel_for_session(db, &user, target).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.join_bundle(&user, server_channel_id(&channel)?, data.confirm)
        .await
        .map(Json)
        .map_err(mesh_error)
}

#[put("/channels/<target>/mesh/heartbeat", data = "<data>")]
pub async fn mesh_heartbeat(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
    data: Json<Heartbeat>,
) -> Result<Json<&'static str>> {
    let channel = channel_for_session(db, &user, target).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.heartbeat(&user, server_channel_id(&channel)?, data.into_inner())
        .await
        .map_err(mesh_error)?;
    Ok(Json("ok"))
}

// Member management (owner / e7 admin): kick, ban for a while, unban. Each answers with
// the refreshed MeshInfo so the client updates the member list without a second request.

#[derive(rocket::serde::Deserialize)]
pub struct BanBody {
    /// How long the member may not join again; absent or 0 = permanent.
    #[serde(default)]
    pub minutes: Option<u64>,
}

/// Kick a member off the channel's network (they may join again).
#[delete("/channels/<target>/mesh/members/<member>")]
pub async fn mesh_kick(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: Reference<'_>,
    member: Reference<'_>,
) -> Result<Json<MeshInfo>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ManageChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.kick(amqp, &user, server_channel_id(&channel)?, &member.id)
        .await
        .map(Json)
        .map_err(invalid)
}

/// Ban a member from the channel's network for a while.
#[put("/channels/<target>/mesh/members/<member>/ban", data = "<data>")]
pub async fn mesh_ban(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: Reference<'_>,
    member: Reference<'_>,
    data: Json<BanBody>,
) -> Result<Json<MeshInfo>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ManageChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.ban(amqp, &user, server_channel_id(&channel)?, &member.id, data.into_inner().minutes)
        .await
        .map(Json)
        .map_err(invalid)
}

/// Lift a ban.
#[delete("/channels/<target>/mesh/members/<member>/ban")]
pub async fn mesh_unban(
    db: &State<Database>,
    amqp: &State<AMQP>,
    user: User,
    target: Reference<'_>,
    member: Reference<'_>,
) -> Result<Json<MeshInfo>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ManageChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.unban(amqp, &user, server_channel_id(&channel)?, &member.id)
        .await
        .map(Json)
        .map_err(invalid)
}

#[derive(rocket::serde::Deserialize)]
pub struct SetIpBody {
    pub ip: String,
}

/// Pick a specific free host address inside the channel's /24.
#[patch("/channels/<target>/mesh", data = "<data>")]
pub async fn mesh_set_ip(
    db: &State<Database>,
    user: User,
    target: Reference<'_>,
    data: Json<SetIpBody>,
) -> Result<Json<MeshInfo>> {
    let channel = channel_with_permission(db, &user, target, ChannelPermission::ViewChannel).await?;
    let mesh = crate::mesh::Mesh { store: &store(db)?, db };
    mesh.set_my_ip(&user, server_channel_id(&channel)?, &data.ip)
        .await
        .map(Json)
        .map_err(invalid)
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
        enable_mesh,
        disable_mesh,
        mesh_info,
        mesh_bundle,
        mesh_bundle_confirmed,
        mesh_heartbeat,
        mesh_kick,
        mesh_ban,
        mesh_unban,
        mesh_set_ip,
        list_nodes,
        runtime_manifest,
        instance_config,
    ]
}