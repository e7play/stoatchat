use revolt_database::util::reference::Reference;
use revolt_database::{Database, User, AMQP};
use revolt_models::v0;
use revolt_result::{create_error, Result};
use rocket::serde::json::Json;
use rocket::State;

/// # Accept Friend Request
///
/// Accept another user's friend request.
#[openapi(tag = "Relationships")]
#[put("/<target>/friend")]
pub async fn add(
    db: &State<Database>,
    amqp: &State<AMQP>,
    mut user: User,
    target: Reference<'_>,
) -> Result<Json<v0::User>> {
    let mut target = target.as_user(db).await?;

    if user.bot.is_some() || (target.bot.is_some() && !revolt_e7::systembot::is_system(&target)) {
        return Err(create_error!(IsBot));
    }

    // e7: the official @systembot accepts immediately and says hello.
    if revolt_e7::systembot::is_system(&target) {
        user.apply_relationship(
            db,
            &mut target,
            revolt_database::RelationshipStatus::Friend,
            revolt_database::RelationshipStatus::Friend,
        )
        .await?;
        revolt_e7::systembot::on_friend_added(db, amqp, &user).await?;
        return Ok(Json(target.into(db, &user).await));
    }

    user.add_friend(db, amqp, &mut target).await?;
    Ok(Json(target.into(db, &user).await))
}
