//! Database operations for SSH keys.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::ssh_key::{self, ActiveModel, Entity as SshKeyEntity, Model as SshKey};

/// Find an SSH key by id.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<SshKey>> {
    SshKeyEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find ssh key by id")
}

/// Find an SSH key by its fingerprint.
pub async fn find_by_fingerprint(
    db: &DatabaseConnection,
    fingerprint: &str,
) -> Result<Option<SshKey>> {
    SshKeyEntity::find()
        .filter(ssh_key::Column::Fingerprint.eq(fingerprint))
        .one(db)
        .await
        .context("db: find ssh key by fingerprint")
}

/// List all SSH keys for a user.
pub async fn list_by_user(db: &DatabaseConnection, user_id: i64) -> Result<Vec<SshKey>> {
    SshKeyEntity::find()
        .filter(ssh_key::Column::UserId.eq(user_id))
        .order_by_asc(ssh_key::Column::CreatedAt)
        .all(db)
        .await
        .context("db: list ssh keys by user")
}

/// Create a new SSH key.
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<SshKey> {
    crate::contention::retry_transaction("add an SSH key", || create_once(db, model.clone())).await
}

async fn create_once(db: &DatabaseConnection, model: ActiveModel) -> Result<SshKey> {
    let txn = db.begin().await?;
    let key = model.insert(&txn).await.context("db: create ssh key")?;
    super::notification_delivery_ops::account_event(
        &txn,
        key.user_id,
        crate::notification::Event::SshKeyAdded,
        None,
        Some(key.title.clone()),
        Some(key.fingerprint.clone()),
    )
    .await?;
    txn.commit().await?;
    Ok(key)
}

/// Record that an SSH key was used, at most once per
/// [`LAST_USED_RESOLUTION`](super::LAST_USED_RESOLUTION).
///
/// `previous` is the `last_used_at` the caller just read with the credential.
/// Within the window this returns without touching the database, so a burst
/// of requests on one credential is reads only.
pub async fn touch_last_used(
    db: &DatabaseConnection,
    id: i64,
    previous: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    let now = chrono::Utc::now();
    if !super::last_used_is_due(previous, now) {
        return Ok(());
    }
    SshKeyEntity::update_many()
        .col_expr(ssh_key::Column::LastUsedAt, Expr::value(now))
        .filter(ssh_key::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: update SSH key last used time")?;
    Ok(())
}

/// Delete an SSH key by id. `Ok(false)` means no such row.
///
/// The caller's lookup and this `DELETE` are two statements, so a concurrent
/// revocation can win in between; reporting `rows_affected` is what lets the
/// route answer 404 instead of confirming a revocation it did not perform.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("notification ssh_key_ops delete", || async {
        let txn = db.begin().await?;
        let before = SshKeyEntity::find_by_id(id).one(&txn).await?;
        let result = SshKeyEntity::delete_by_id(id)
            .exec(&txn)
            .await
            .context("db: delete ssh key")?;
        if result.rows_affected > 0 {
            if let Some(key) = before {
                super::notification_delivery_ops::account_event(
                    &txn,
                    key.user_id,
                    crate::notification::Event::SshKeyRemoved,
                    None,
                    Some(key.title),
                    Some(key.fingerprint),
                )
                .await?;
            }
        }
        txn.commit().await?;
        Ok(result.rows_affected > 0)
    })
    .await
}
