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

use super::repo_redirect_ops::{self, Namespace};
use super::{org_ops, user_ops};
use crate::entities::{organization, repo_collaborator, repository, user};
use crate::namespace_locks;
use crate::user_grants::{self, Principals};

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
    #[error("only the repository owner can do this")]
    Owner,
    /// Not in a namespace of this kind, or not on a role this low.
    #[error("you may not create a repository under this owner")]
    Newcomer,
    #[error(
        "that name still leads to a repository that used to have it; only the account or the \
         organization's owners and admins may reuse it"
    )]
    FollowedAddress,
}

/// Who asks for a change of a repository, and the right it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    Administrator(i64),
    Owner(i64),
}

impl Asker {
    pub fn user_id(self) -> i64 {
        match self {
            Self::Administrator(id) | Self::Owner(id) => id,
        }
    }
}

/// [`NotAdministrator`] if `by` has not the right any more to change `repo_id` in
/// `transaction`, which holds `org_id`, the organization the repository is in, and is
/// the writer on SQLite.
pub(super) async fn ask_again(
    transaction: &DatabaseTransaction,
    repo_id: i64,
    org_id: Option<i64>,
    by: Asker,
) -> Result<()> {
    lock_repository(transaction, repo_id).await?;
    lock_grant(transaction, repo_id, by.user_id()).await?;
    let repo = repository::Entity::find_by_id(repo_id)
        .filter(repository::Column::DeletedAt.is_null())
        .one(transaction)
        .await
        .context("db: read the repository that is written to")?
        // One that moved to another organization meanwhile: that one is not locked.
        .filter(|repo| repo.org_id == org_id);
    let allowed = match (repo, by) {
        (None, _) => false,
        (Some(repo), Asker::Administrator(id)) => administers(transaction, &repo, id).await?,
        (Some(repo), Asker::Owner(id)) => match repo.org_id {
            Some(org_id) => org_ops::role_lacking(transaction, org_id, id, true)
                .await?
                .is_none(),
            None => repo.owner_id == id,
        },
    };
    match (allowed, by) {
        (true, _) => Ok(()),
        (false, Asker::Administrator(_)) => Err(NotAdministrator::Repository.into()),
        (false, Asker::Owner(_)) => Err(NotAdministrator::Owner.into()),
    }
}

/// Whether a member holding `role` may bring a repository into `org` — create
/// it there, fork or transfer it in, import it.
///
/// The one place that decides it, for every door and for the clients the API
/// tells: a new repository takes a name in the organization's namespace, so it
/// is a right over the organization and not something membership brings along,
/// unless an owner has said so for this organization.
pub fn may_create_repositories(org: &organization::Model, role: &str) -> bool {
    may_reuse_addresses(role) || (org.members_can_create_repos && role == "member")
}

/// Whether a member holding `role` may give a repository a name that still
/// leads to another one, left behind by a rename or a transfer.
///
/// Whoever follows that address arrives at the new repository from then on
/// (audit finding F6). That is why `members_can_create_repos` does not reach
/// this far: it hands out free names.
pub fn may_reuse_addresses(role: &str) -> bool {
    matches!(role, "owner" | "admin")
}

/// [`NotAdministrator`] if `by` has not the right any more to give a repository the
/// address `name` in `namespace`, which `transaction` holds if it is an organization's.
/// `resident` is the repository that has been in that namespace and only changes its
/// name; one that comes from outside takes the right to create one as well.
///
/// An organization that is gone took everybody's role with it. That is no refusal:
/// whoever writes the row finds it closed and says so.
pub(super) async fn ask_for_address(
    transaction: &DatabaseTransaction,
    namespace: Namespace,
    name: &str,
    resident: Option<i64>,
    by: i64,
) -> Result<()> {
    let governs = match namespace {
        Namespace::User(id) => id == by,
        Namespace::Org(org_id) => {
            let org = organization::Entity::find_by_id(org_id)
                .filter(organization::Column::DeletedAt.is_null())
                .one(transaction)
                .await
                .context("db: read the organization a repository comes into")?;
            let Some(org) = org else { return Ok(()) };
            let role = org_ops::find_org_member(transaction, org_id, by)
                .await?
                .map(|member| member.role);
            let role = role.as_deref();
            if resident.is_none() && !role.is_some_and(|role| may_create_repositories(&org, role)) {
                return Err(NotAdministrator::Newcomer.into());
            }
            role.is_some_and(may_reuse_addresses)
        }
    };
    let followed = !governs
        && repo_redirect_ops::target(transaction, namespace, name)
            .await?
            .is_some_and(|target| Some(target.id) != resident);
    if followed {
        return Err(NotAdministrator::FollowedAddress.into());
    }
    Ok(())
}

/// The organization to lock for a write to `repo_id`. It only says that, and is asked
/// for outside the transaction: the first plain read in one fixes what MySQL shows to
/// all the later ones.
pub(super) async fn organization_of(db: &DatabaseConnection, repo_id: i64) -> Result<Option<i64>> {
    let repo = repository::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("db: find the organization of a repository")?;
    Ok(repo.and_then(|repo| repo.org_id))
}

/// Begin a transaction that writes into repository `repo_id` for `by`, an
/// administrator of it. [`NotAdministrator`] if `by` is none. `None` is the
/// server's own word, which nobody can take away.
pub async fn begin_in_repository(
    db: &DatabaseConnection,
    repo_id: i64,
    by: Option<i64>,
) -> Result<DatabaseTransaction> {
    let (transaction, _) = begin_naming(db, repo_id, by, &[]).await?;
    Ok(transaction)
}

/// [`begin_in_repository`] for a write that names the accounts `named`, which it holds
/// from here on as well: accounts come before the repository
/// ([`crate::namespace_locks`]), and a row that names one locks it. The author of a key
/// or a webhook is named in it, so `by` is among them. The accounts come back with it.
pub(super) async fn begin_naming(
    db: &DatabaseConnection,
    repo_id: i64,
    by: Option<i64>,
    named: &[i64],
) -> Result<(DatabaseTransaction, Principals)> {
    let Some(by) = by else {
        let transaction = db
            .begin()
            .await
            .context("db: begin a write to a repository")?;
        let held = user_grants::lock_principals(&transaction, named).await?;
        return Ok((transaction, held));
    };
    let org_id = organization_of(db, repo_id).await?;
    let transaction = db
        .begin()
        .await
        .context("db: begin a write to a repository")?;
    if let Some(org_id) = org_id {
        org_ops::lock_org(&transaction, org_id).await?;
    }
    let held = user_grants::lock_principals(&transaction, &[named, &[by]].concat()).await?;
    if let Err(refusal) = ask_again(&transaction, repo_id, org_id, Asker::Administrator(by)).await {
        return refused(transaction, refusal).await;
    }
    Ok((transaction, held))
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

/// [`begin_on_instance`] for a write about the account `target`, which it holds as
/// well when somebody asks: both at once and by id, as whoever takes a right from
/// one of the two does.
pub(super) async fn begin_about_account(
    db: &DatabaseConnection,
    by: Option<i64>,
    target: i64,
) -> Result<DatabaseTransaction> {
    let transaction = db
        .begin()
        .await
        .context("db: begin an administrator's write")?;
    if let Err(refusal) = hold_account_and_administrator(&transaction, by, target).await {
        return refused(transaction, refusal).await;
    }
    Ok(transaction)
}

/// The question of [`begin_about_account`], in a transaction there is.
pub(super) async fn hold_account_and_administrator(
    transaction: &DatabaseTransaction,
    by: Option<i64>,
    target: i64,
) -> Result<()> {
    if let (Some(by), true) = (
        by,
        transaction.get_database_backend() != DatabaseBackend::Sqlite,
    ) {
        let held = namespace_locks::lock_accounts(transaction, [by, target]).await?;
        return match held.get(&by) {
            Some(account) if user_ops::is_open_administrator(account) => Ok(()),
            _ => Err(NotAdministrator::Instance.into()),
        };
    }
    // One writer at a time on SQLite, and this is its first write.
    require_instance_administrator(transaction, by).await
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
