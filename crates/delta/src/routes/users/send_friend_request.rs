// use revolt_database::util::reference::Reference;
use revolt_database::{Database, User, AMQP};
use revolt_models::v0;
use revolt_result::{create_error, Result};
use rocket::serde::json::Json;
use rocket::State;

/// # Send Friend Request
///
/// Send a friend request to another user.
#[openapi(tag = "Relationships")]
#[post("/friend", data = "<data>")]
pub async fn send_friend_request(
    db: &State<Database>,
    amqp: &State<AMQP>,
    mut user: User,
    data: Json<v0::DataSendFriendRequest>,
) -> Result<Json<v0::User>> {
    if let Some((username, discriminator)) = data.username.split_once('#') {
        // e7: the official @systembot is unique, so its discriminator is optional.
        let mut target = if username.eq_ignore_ascii_case(revolt_e7::systembot::SYSTEMBOT_USERNAME) {
            revolt_e7::systembot::ensure(db).await?
        } else {
            db.fetch_user_by_username(username, discriminator).await?
        };

        if user.bot.is_some() || (target.bot.is_some() && !revolt_e7::systembot::is_system(&target)) {
            return Err(create_error!(IsBot));
        }

        // e7: the official @systembot accepts immediately and says hello.
        if revolt_e7::systembot::is_system(&target) {
            // The welcome DM is what creates the channel; if it exists we already greeted.
            let already = db
                .find_direct_message_channel(&user.id, &target.id)
                .await
                .is_ok();
            user.apply_relationship(
                db,
                &mut target,
                revolt_database::RelationshipStatus::Friend,
                revolt_database::RelationshipStatus::Friend,
            )
            .await?;
            if !already {
                revolt_e7::systembot::on_friend_added(db, amqp, &user).await?;
            }
            return Ok(Json(target.into(db, &user).await));
        }

        user.add_friend(db, amqp, &mut target).await?;
        Ok(Json(target.into(db, &user).await))
    } else if data.username.eq_ignore_ascii_case(revolt_e7::systembot::SYSTEMBOT_USERNAME) {
        // e7: bare "systembot" without a discriminator.
        let mut target = revolt_e7::systembot::ensure(db).await?;
        user.apply_relationship(
            db,
            &mut target,
            revolt_database::RelationshipStatus::Friend,
            revolt_database::RelationshipStatus::Friend,
        )
        .await?;
        revolt_e7::systembot::on_friend_added(db, amqp, &user).await?;
        Ok(Json(target.into(db, &user).await))
    } else {
        Err(create_error!(InvalidProperty))
    }
}
