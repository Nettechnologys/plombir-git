//! Lease and erase mandatory warnings that survived deletion of their account.
use crate::entities::{notification_delivery as delivery, retired_notification_warning as warning};
use crate::notification::{Event, Metadata};
use anyhow::Result;
use chrono::{DateTime, Utc};
use sea_orm::{sea_query::Expr, *};

/// Called in the same transaction as the user DELETE, after the account lock.
/// A sender can be between network acceptance and acknowledgement. Retain its
/// lease as well as the original deadline and attempt count.
pub(super) async fn preserve(txn: &DatabaseTransaction, user_id: i64) -> Result<()> {
    let rows = delivery::Entity::find()
        .filter(delivery::Column::UserId.eq(user_id))
        .filter(delivery::Column::EventKey.eq(Event::NotificationSettingsChanged.key()))
        .filter(delivery::Column::IsTest.eq(false))
        .filter(delivery::Column::AdminOnly.eq(false))
        .filter(delivery::Column::RepoId.is_null())
        .filter(delivery::Column::Channel.is_in(["email", "telegram"]))
        .filter(delivery::Column::PreviousDestinationEncrypted.is_not_null())
        .filter(delivery::Column::Status.is_in(["queued", "inflight"]))
        .filter(delivery::Column::ExpiresAt.gt(Utc::now()))
        .lock_exclusive()
        .all(txn)
        .await?;
    for row in rows {
        let Some(destination) = row.previous_destination_encrypted else {
            continue;
        };
        let Ok(metadata) = serde_json::from_str::<Metadata>(&row.metadata) else {
            continue;
        };
        if metadata.organization_owner_id.is_some() {
            continue;
        }
        warning::ActiveModel {
            id: Set(row.id),
            channel: Set(row.channel),
            changed: Set(serde_json::to_string(&metadata.bounded().changed)?),
            destination_encrypted: Set(destination),
            token_encrypted: Set(row.previous_token_encrypted),
            locale: Set(row.prior_locale.unwrap_or_else(|| "en".into())),
            attempts: Set(row.attempts),
            lease_token: Set(row.lease_token),
            next_attempt_at: Set(row.lease_until.unwrap_or(row.next_attempt_at)),
            created_at: Set(row.created_at),
            expires_at: Set(row.expires_at),
        }
        .insert(txn)
        .await?;
    }
    Ok(())
}

fn eligible(now: DateTime<Utc>) -> Condition {
    Condition::all()
        .add(warning::Column::NextAttemptAt.lte(now))
        .add(warning::Column::ExpiresAt.gt(now))
        .add(warning::Column::Attempts.lt(6))
}

pub async fn due(db: &impl ConnectionTrait, limit: u64) -> Result<Vec<i64>> {
    Ok(warning::Entity::find()
        .select_only()
        .column(warning::Column::Id)
        .filter(eligible(Utc::now()))
        .order_by_asc(warning::Column::NextAttemptAt)
        .order_by_asc(warning::Column::Id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await?)
}

pub async fn claim(db: &impl ConnectionTrait, id: i64) -> Result<Option<warning::Model>> {
    let now = Utc::now();
    let lease = uuid::Uuid::new_v4().to_string();
    let result = warning::Entity::update_many()
        .col_expr(
            warning::Column::Attempts,
            Expr::col(warning::Column::Attempts).add(1),
        )
        .col_expr(warning::Column::LeaseToken, Expr::value(lease.clone()))
        .col_expr(
            warning::Column::NextAttemptAt,
            Expr::value(now + chrono::Duration::seconds(60)),
        )
        .filter(warning::Column::Id.eq(id))
        .filter(eligible(now))
        .exec(db)
        .await?;
    if result.rows_affected == 0 {
        return Ok(None);
    }
    Ok(warning::Entity::find_by_id(id)
        .filter(warning::Column::LeaseToken.eq(lease))
        .one(db)
        .await?)
}

/// Delete on terminal settlement. On retry, keep the same expiry. A preparation
/// that never attempted a send returns the attempt the claim counted.
pub async fn settle(
    db: &impl ConnectionTrait,
    id: i64,
    lease: &str,
    retry: Option<DateTime<Utc>>,
    return_attempt: bool,
) -> Result<()> {
    let held = Condition::all()
        .add(warning::Column::Id.eq(id))
        .add(warning::Column::LeaseToken.eq(lease));
    if let Some(next) = retry {
        let mut update = warning::Entity::update_many()
            .col_expr(
                warning::Column::LeaseToken,
                Expr::value(Option::<String>::None),
            )
            .col_expr(warning::Column::NextAttemptAt, Expr::value(next));
        if return_attempt {
            update = update.col_expr(
                warning::Column::Attempts,
                Expr::col(warning::Column::Attempts).sub(1),
            );
        }
        update.filter(held).exec(db).await?;
    } else {
        warning::Entity::delete_many().filter(held).exec(db).await?;
    }
    Ok(())
}

pub async fn cleanup(db: &impl ConnectionTrait) -> Result<()> {
    let now = Utc::now();
    warning::Entity::delete_many()
        .filter(
            Condition::any()
                .add(warning::Column::ExpiresAt.lte(now))
                .add(
                    Condition::all()
                        .add(warning::Column::Attempts.gte(6))
                        .add(warning::Column::NextAttemptAt.lte(now)),
                ),
        )
        .exec(db)
        .await?;
    Ok(())
}
