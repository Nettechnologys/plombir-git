//! Database operations for repository deploy keys.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::deploy_key::{
    self, ActiveModel, Entity as DeployKeyEntity, Model as DeployKey,
};

pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<DeployKey>> {
    DeployKeyEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find deploy key by id")
}

pub async fn find_by_fingerprint(
    db: &DatabaseConnection,
    fingerprint: &str,
) -> Result<Option<DeployKey>> {
    DeployKeyEntity::find()
        .filter(deploy_key::Column::Fingerprint.eq(fingerprint))
        .one(db)
        .await
        .context("db: find deploy key by fingerprint")
}

pub async fn list_by_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<DeployKey>> {
    DeployKeyEntity::find()
        .filter(deploy_key::Column::RepoId.eq(repo_id))
        .order_by_asc(deploy_key::Column::CreatedAt)
        .all(db)
        .await
        .context("db: list deploy keys by repository")
}

/// Add a deploy key. Whoever it names as its author has to administer the
/// repository when it is written ([`super::administration_ops`]).
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<DeployKey> {
    crate::contention::retry_transaction("create a deploy key", || create_once(db, model.clone()))
        .await
}

async fn create_once(db: &DatabaseConnection, model: ActiveModel) -> Result<DeployKey> {
    let by = model.created_by_id.clone().take().flatten();
    let repo_id = *model.repo_id.as_ref();
    let txn = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
    let key = model.insert(&txn).await.context("db: create deploy key")?;
    record(
        &txn,
        &key,
        crate::notification::Event::DeployKeyAdded,
        key.created_by_id,
    )
    .await?;
    txn.commit().await?;
    Ok(key)
}

/// Record that a deploy key was used, at most once per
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
    DeployKeyEntity::update_many()
        .col_expr(deploy_key::Column::LastUsedAt, Expr::value(now))
        .filter(deploy_key::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: update deploy key last used time")?;
    Ok(())
}

/// Delete a deploy key by id, for `by`, an administrator of its repository.
/// `Ok(false)` means no such row.
///
/// The caller's lookup and this `DELETE` are two statements, so a concurrent
/// revocation can win in between; reporting `rows_affected` is what lets the
/// route answer 404 instead of confirming a revocation it did not perform.
pub async fn delete_by_id(db: &DatabaseConnection, by: Option<i64>, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("notification deploy_key_ops delete", || async {
        let Some(key) = find_by_id(db, id).await? else {
            return Ok(false);
        };
        let txn = super::administration_ops::begin_in_repository(db, key.repo_id, by).await?;
        let deleted = delete_in(&txn, id).await?;
        txn.commit().await?;
        Ok(deleted)
    })
    .await
}

/// [`delete_by_id`] as a step of the caller's transaction.
pub async fn delete_in(txn: &impl ConnectionTrait, id: i64) -> Result<bool> {
    let before = DeployKeyEntity::find_by_id(id).one(txn).await?;
    let result = DeployKeyEntity::delete_by_id(id)
        .exec(txn)
        .await
        .context("db: delete deploy key")?;
    if result.rows_affected == 0 {
        return Ok(false);
    }
    if let Some(key) = before {
        record(
            txn,
            &key,
            crate::notification::Event::DeployKeyRemoved,
            crate::notification::current_actor_id(),
        )
        .await?;
    }
    Ok(true)
}

/// Tell the owners of the repository, and whoever did it. Anybody who
/// administers a repository can add a key that opens it, so its owners hear of
/// a key they did not add.
async fn record(
    db: &impl ConnectionTrait,
    key: &DeployKey,
    event: crate::notification::Event,
    actor: Option<i64>,
) -> Result<()> {
    let repo = crate::entities::repository::Entity::find_by_id(key.repo_id)
        .one(db)
        .await?
        .context("db: find repository for deploy key notice")?;
    let (repo_name, owners) =
        super::security_notification_ops::repo_name_and_owners(db, &repo).await?;
    let mut recipients = std::collections::BTreeSet::new();
    recipients.extend(actor);
    recipients.extend(owners);
    let mut notices = Vec::with_capacity(recipients.len());
    for recipient in recipients {
        let mut notice = super::notification_delivery_ops::QueueEvent::security(
            recipient,
            event,
            Some(key.title.clone()),
        );
        notice.metadata.fingerprint = Some(key.fingerprint.clone());
        notice.metadata.subject = Some(repo_name.clone());
        notice.metadata.changed = vec![if key.read_only {
            "deploy_key_read_only"
        } else {
            "deploy_key_push"
        }
        .into()];
        notice.metadata.link = Some(format!("/{repo_name}/settings/deploy-keys"));
        if Some(recipient) != actor {
            notice.metadata.organization_owner_id = repo.org_id;
            notice.metadata.ip = None;
            notice.metadata.device = None;
        }
        notice.repo_id = Some(key.repo_id);
        notice.admin_only = true;
        notices.push(notice);
    }
    super::notification_delivery_ops::enqueue_many(db, &notices).await
}
