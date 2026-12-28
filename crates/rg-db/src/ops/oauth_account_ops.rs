//! OAuth account operations.
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::oauth_account;
pub use crate::entities::oauth_account::Entity;
use crate::exact;

/// Find an OAuth account by provider + provider_user_id.
pub async fn find_by_provider_and_uid(
    db: &DatabaseConnection,
    provider: &str,
    provider_user_id: &str,
) -> Result<Option<oauth_account::Model>, DbErr> {
    Entity::find()
        .filter(exact::eq(
            db.get_database_backend(),
            oauth_account::Column::Provider,
            provider,
        ))
        .filter(exact::eq(
            db.get_database_backend(),
            oauth_account::Column::ProviderUserId,
            provider_user_id,
        ))
        .one(db)
        .await
}

/// Find all OAuth accounts for a user.
pub async fn find_by_user_id(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<oauth_account::Model>, DbErr> {
    Entity::find()
        .filter(oauth_account::Column::UserId.eq(user_id))
        .all(db)
        .await
}

pub async fn count_by_provider(db: &DatabaseConnection, provider: &str) -> Result<u64, DbErr> {
    Entity::find()
        .filter(exact::eq(
            db.get_database_backend(),
            oauth_account::Column::Provider,
            provider,
        ))
        .count(db)
        .await
}

/// Create an OAuth account link, converging with a concurrent first callback.
///
/// The row carries no credentials — the provider's tokens were dropped by
/// `m20260822_000002_drop_oauth_account_tokens` — so an existing link has
/// nothing left to overwrite and the "update" half is just its `updated_at`,
/// which is when this identity last signed in.
///
/// `(provider, provider_user_id)` is UNIQUE
/// (`m20260608_000002_oauth_accounts_unique`). Two callbacks of the same first
/// login can both attempt the insert; one of them meets the constraint. That
/// loss says the row this call wanted now exists — which is the outcome the
/// caller asked for — so it is resolved by re-reading and touching the winner's
/// row, not by handing the caller a constraint error.
///
/// Only a UNIQUE violation is treated that way. A foreign key failure (the
/// `user_id` does not exist), a broken connection or any other insert error
/// stays an error: the row genuinely was not written.
///
/// `None` means the winner's row was explicitly removed before this callback
/// could touch it. That is a state conflict for the callback, not permission to
/// recreate the newer unlink.
pub async fn link(
    db: &DatabaseConnection,
    user_id: i64,
    provider: &str,
    provider_user_id: &str,
    provider_username: &str,
    email: &str,
) -> Result<Option<oauth_account::Model>, DbErr> {
    crate::contention::retry_transaction("link an account to a provider", || async {
        Ok(link_once(
            db,
            user_id,
            provider,
            provider_user_id,
            provider_username,
            email,
        )
        .await?)
    })
    .await
    .map_err(crate::notification::db_error)
}

async fn link_once(
    db: &DatabaseConnection,
    user_id: i64,
    provider: &str,
    provider_user_id: &str,
    provider_username: &str,
    email: &str,
) -> Result<Option<oauth_account::Model>, DbErr> {
    let now = chrono::Utc::now();
    let am = oauth_account::ActiveModel {
        id: NotSet,
        user_id: Set(user_id),
        provider: Set(provider.to_string()),
        provider_user_id: Set(provider_user_id.to_string()),
        provider_username: Set(provider_username.to_string()),
        email: Set(email.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let txn = db.begin().await?;
    match am.insert(&txn).await {
        Ok(inserted) => {
            super::notification_delivery_ops::account_event(
                &txn,
                user_id,
                crate::notification::Event::ExternalLoginLinked,
                None,
                Some(provider.into()),
                None,
            )
            .await
            .map_err(crate::notification::db_error)?;
            txn.commit().await?;
            Ok(Some(inserted))
        }
        Err(error) if crate::is_unique_violation(&error) => {
            txn.rollback().await?;
            // Lost the race for the first row. Whoever won holds this exact
            // identity, so treat it the way the existing-row branch would.
            match find_by_provider_and_uid(db, provider, provider_user_id).await? {
                Some(existing) if existing.user_id == user_id => {
                    touch_existing(db, existing.id).await
                }
                // Somebody else's, which the caller tells from the row.
                Some(existing) => Ok(Some(existing)),
                // The row is not there after all, so the collision was on some
                // other constraint. Report the original failure rather than
                // inventing a reason for it.
                None => Err(error),
            }
        }
        Err(error) => {
            txn.rollback().await?;
            Err(error)
        }
    }
}

/// Create the account behind a first SSO login **and** its first link, as one
/// transaction.
///
/// The two rows used to be two statements, and the gap between them was
/// load-bearing for the wrong reason: a concurrent callback of the same login
/// could find the new account by its email before the link existed, so the
/// race resolution had to adopt "whoever holds this address" — the very rule
/// that let a pre-registered account capture somebody's provider identity
/// (card_4753cfe7b985). With both rows committed together, a concurrent
/// callback sees either nothing or the link, and the link alone is enough to
/// identify the winner.
///
/// Any failure — a UNIQUE violation on the username, the email or the
/// identity included — rolls back both rows and is returned unchanged; the
/// caller decides what a collision means.
pub async fn link_with_new_user(
    db: &DatabaseConnection,
    username: &str,
    email: &str,
    display_name: &str,
    provider: &str,
    provider_user_id: &str,
    provider_username: &str,
) -> Result<(crate::entities::user::Model, oauth_account::Model), DbErr> {
    crate::contention::retry_transaction("create an account behind a sign-in", || async {
        Ok(link_with_new_user_once(
            db,
            username,
            email,
            display_name,
            provider,
            provider_user_id,
            provider_username,
        )
        .await?)
    })
    .await
    .map_err(crate::notification::db_error)
}

async fn link_with_new_user_once(
    db: &DatabaseConnection,
    username: &str,
    email: &str,
    display_name: &str,
    provider: &str,
    provider_user_id: &str,
    provider_username: &str,
) -> Result<(crate::entities::user::Model, oauth_account::Model), DbErr> {
    let transaction = db.begin().await?;
    let written: Result<_, DbErr> = async {
        let user = crate::ops::user_ops::oauth_user_model(username, email, "", display_name)
            .insert(&transaction)
            .await?;
        let now = chrono::Utc::now();
        let link = oauth_account::ActiveModel {
            id: NotSet,
            user_id: Set(user.id),
            provider: Set(provider.to_string()),
            provider_user_id: Set(provider_user_id.to_string()),
            provider_username: Set(provider_username.to_string()),
            email: Set(email.to_string()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&transaction)
        .await?;
        super::notification_delivery_ops::account_event(
            &transaction,
            user.id,
            crate::notification::Event::ExternalLoginLinked,
            None,
            Some(provider.into()),
            None,
        )
        .await
        .map_err(crate::notification::db_error)?;
        Ok((user, link))
    }
    .await;
    match written {
        Ok(rows) => {
            transaction.commit().await?;
            Ok(rows)
        }
        Err(error) => {
            // Whoever calls tells by the error whether to come back: a connection
            // that is lost fails both.
            if let Err(rollback_error) = transaction.rollback().await {
                tracing::error!(
                    error = %rollback_error,
                    "could not roll back the account of a first sign-in that was not written"
                );
            }
            Err(error)
        }
    }
}

/// Record that an already-observed link was used again.
///
/// The callback's lookup and this write are separate statements. An explicit
/// unlink can therefore win between them; `None` represents that ordinary
/// absence without leaking SeaORM's backend-shaped `RecordNotUpdated`. This is
/// update-only by construction, so it cannot answer the unlink by recreating
/// the row.
pub async fn touch_existing(
    db: &DatabaseConnection,
    id: i64,
) -> Result<Option<oauth_account::Model>, DbErr> {
    let result = Entity::update_many()
        .col_expr(
            oauth_account::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(oauth_account::Column::Id.eq(id))
        .exec(db)
        .await?;
    if result.rows_affected > 1 {
        return Err(DbErr::Custom(format!(
            "OAuth account touch affected {} rows for id {id}",
            result.rows_affected
        )));
    }

    // MySQL may report zero affected rows for a no-op UPDATE. Re-read the same
    // stable identity on every backend to distinguish that from a winning
    // unlink. A DELETE after the UPDATE but before this read is also absence,
    // which is the correct callback outcome.
    Entity::find_by_id(id).one(db).await
}

/// Delete an OAuth account by id, scoped to its owner. Returns true if a row
/// was removed.
///
/// The scoping filter and the delete are one statement, so the row cannot go
/// away between them: two concurrent unlinks of the same link produce one
/// `true` and one `false`, and only the `true` may be reported as an unlink.
/// A `user_id` that does not own `id` is likewise `false` — indistinguishable
/// from "no such link", which is what the caller answers either way.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64, user_id: i64) -> Result<bool, DbErr> {
    crate::contention::retry_transaction("notification oauth_account_ops delete", || async {
        let txn = db.begin().await?;
        let before = Entity::find_by_id(id)
            .filter(oauth_account::Column::UserId.eq(user_id))
            .one(&txn)
            .await?;
        let res = Entity::delete_many()
            .filter(oauth_account::Column::Id.eq(id))
            .filter(oauth_account::Column::UserId.eq(user_id))
            .exec(&txn)
            .await?;
        if res.rows_affected > 0 {
            if let Some(link) = before {
                super::notification_delivery_ops::account_event(
                    &txn,
                    user_id,
                    crate::notification::Event::ExternalLoginUnlinked,
                    None,
                    Some(link.provider),
                    None,
                )
                .await
                .map_err(crate::notification::db_error)?;
            }
        }
        txn.commit().await?;
        Ok(res.rows_affected > 0)
    })
    .await
    .map_err(crate::notification::db_error)
}
