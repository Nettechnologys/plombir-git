//! Writing on the word of somebody who administers a repository, an organization
//! or the instance.
//!
//! A route asks for the right when the request comes in, and the row is written
//! some time later. A key, a webhook or a mirror opens the repository on its own
//! from then on, so the right is asked for once more by the transaction that
//! writes it, under a lock that every way of taking the right away needs too:
//! either the withdrawal is seen here and the write refused, or it waits, and
//! its own look at what the person left finds the row (card_ac4c407823df).

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use super::{org_ops, user_ops};
use crate::entities::{repo_collaborator, repository, user};

/// Whoever asked for the write may not, or not any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotAdministrator {
    #[error("only administrators of the repository can do this")]
    Repository,
    #[error("only organization owners and admins can do this")]
    Organization,
    /// The words of the routes that only an administrator of the instance may use.
    #[error("admin required")]
    Instance,
}

/// Begin a transaction that writes into repository `repo_id` for `by`, an
/// administrator of it. [`NotAdministrator`] if `by` is none. `None` is the
/// server's own word, which nobody can take away.
pub async fn begin_in_repository(
    db: &DatabaseConnection,
    repo_id: i64,
    by: Option<i64>,
) -> Result<DatabaseTransaction> {
    let Some(by) = by else {
        return db
            .begin()
            .await
            .context("db: begin a write to a repository");
    };
    // Only says which organization to lock, and outside the transaction: the
    // first plain read in one fixes what MySQL shows to all the later ones.
    let org_id = repository::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("db: find the organization of a repository")?
        .and_then(|repo| repo.org_id);
    let transaction = db
        .begin()
        .await
        .context("db: begin a write to a repository")?;
    if let Some(org_id) = org_id {
        org_ops::lock_org(&transaction, org_id).await?;
    }
    lock_repository(&transaction, repo_id).await?;
    lock_grant(&transaction, repo_id, by).await?;
    let repo = repository::Entity::find_by_id(repo_id)
        .filter(repository::Column::DeletedAt.is_null())
        .one(&transaction)
        .await
        .context("db: read the repository that is written to")?;
    // One that moved to another organization meanwhile: that one is not locked.
    let allowed = match repo.filter(|repo| repo.org_id == org_id) {
        Some(repo) => administers(&transaction, &repo, by).await?,
        None => false,
    };
    if !allowed {
        return refused(transaction, NotAdministrator::Repository.into()).await;
    }
    Ok(transaction)
}

/// [`begin_in_repository`] for what belongs to the organization itself, which
/// its owners and admins run.
pub async fn begin_in_organization(
    db: &DatabaseConnection,
    org_id: i64,
    by: Option<i64>,
) -> Result<DatabaseTransaction> {
    let transaction = db
        .begin()
        .await
        .context("db: begin a write to an organization")?;
    let Some(by) = by else {
        return Ok(transaction);
    };
    org_ops::lock_org(&transaction, org_id).await?;
    if org_ops::role_lacking(&transaction, org_id, by, false)
        .await?
        .is_some()
    {
        return refused(transaction, NotAdministrator::Organization.into()).await;
    }
    Ok(transaction)
}

/// [`begin_in_repository`] for what belongs to the instance, which its
/// administrators run. `None` is also the word of whoever runs commands on its
/// host.
///
/// The administrator's own row is what is locked. Demoting, deactivating and
/// deleting the account write it too: either the withdrawal is seen here, or it
/// waits until this transaction has ended (card_f4cbaa4879b4).
///
/// It is the first statement, so on SQLite it takes the writer slot, and on
/// MySQL it comes before the read that fixes what the later ones see. It holds an
/// account (step 2 of [`crate::namespace_locks`]): a caller that locks an
/// organization as well locks that first and calls
/// [`require_instance_administrator`].
pub async fn begin_on_instance(
    db: &DatabaseConnection,
    by: Option<i64>,
) -> Result<DatabaseTransaction> {
    let transaction = db
        .begin()
        .await
        .context("db: begin an administrator's write")?;
    if let Err(refusal) = require_instance_administrator(&transaction, by).await {
        return refused(transaction, refusal).await;
    }
    Ok(transaction)
}

/// The question of [`begin_on_instance`], in a transaction there is.
pub(super) async fn require_instance_administrator(
    transaction: &DatabaseTransaction,
    by: Option<i64>,
) -> Result<()> {
    let Some(by) = by else {
        return Ok(());
    };
    let held = user::Entity::update_many()
        .col_expr(
            user::Column::SessionVersion,
            Expr::col(user::Column::SessionVersion).into(),
        )
        .filter(user::Column::Id.eq(by))
        .filter(user_ops::open_administrator())
        .exec(transaction)
        .await
        .context("db: hold the administrator's account")?;
    if held.rows_affected == 0 {
        return Err(NotAdministrator::Instance.into());
    }
    Ok(())
}

/// Undo `transaction` and report `refusal`.
pub(super) async fn refused<T>(
    transaction: DatabaseTransaction,
    refusal: anyhow::Error,
) -> Result<T> {
    transaction
        .rollback()
        .await
        .context("db: roll back a refused write")?;
    Err(refusal)
}

/// Lock the row of `repo_id` until `transaction` ends, with a write that changes
/// nothing, as [`org_ops::lock_org`] does.
pub async fn lock_repository(transaction: &DatabaseTransaction, repo_id: i64) -> Result<()> {
    repository::Entity::update_many()
        .col_expr(
            repository::Column::UpdatedAt,
            Expr::col(repository::Column::UpdatedAt).into(),
        )
        .filter(repository::Column::Id.eq(repo_id))
        .exec(transaction)
        .await
        .context("db: lock the repository")?;
    Ok(())
}

/// Lock the grant `user_id` holds on `repo_id`, if any, against its removal.
pub async fn lock_grant(
    transaction: &DatabaseTransaction,
    repo_id: i64,
    user_id: i64,
) -> Result<()> {
    repo_collaborator::Entity::update_many()
        .col_expr(
            repo_collaborator::Column::Permission,
            Expr::col(repo_collaborator::Column::Permission).into(),
        )
        .filter(repo_collaborator::Column::RepoId.eq(repo_id))
        .filter(repo_collaborator::Column::UserId.eq(user_id))
        .exec(transaction)
        .await
        .context("db: lock a collaborator's grant")?;
    Ok(())
}

/// The rule of `rg_core::repo::service::can_admin_repo`, on the rows this
/// transaction holds.
async fn administers(
    transaction: &DatabaseTransaction,
    repo: &repository::Model,
    user_id: i64,
) -> Result<bool> {
    let through_org = match repo.org_id {
        Some(org_id) => {
            org_ops::level_through_org(transaction, org_id, user_id, Default::default()).await?
        }
        None if repo.owner_id == user_id => Some("admin"),
        None => None,
    };
    if through_org == Some("admin") {
        return Ok(true);
    }
    let grant = repo_collaborator::Entity::find()
        .filter(repo_collaborator::Column::RepoId.eq(repo.id))
        .filter(repo_collaborator::Column::UserId.eq(user_id))
        .one(transaction)
        .await
        .context("db: read the grant of whoever writes")?;
    Ok(grant.is_some_and(|grant| grant.permission == "admin"))
}
