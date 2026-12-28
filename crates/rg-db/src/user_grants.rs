//! One transactional writer for every user-id authorization allow-list.
//!
//! The three APIs keep their historical JSON columns because those columns are
//! part of their response contracts.  The same grants also live in normalized
//! relations with foreign keys.  [`replace`] is the only production writer of
//! both representations and updates them in one transaction.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{bail, Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use thiserror::Error;

use crate::entities::{
    ci_environment, ci_environment_approver_grant, protected_branch, protected_branch_push_grant,
    protected_tag, protected_tag_push_grant, user,
};

/// The relational allow-list being read or replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    ProtectedBranch(i64),
    ProtectedTag(i64),
    CiEnvironment(i64),
}

impl Target {
    fn label(self) -> &'static str {
        match self {
            Self::ProtectedBranch(_) => "protected branch push grant",
            Self::ProtectedTag(_) => "protected tag push grant",
            Self::CiEnvironment(_) => "CI environment approver grant",
        }
    }
}

/// Request-level failures shared by branch, tag and environment writers.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum InvalidPrincipal {
    #[error("user grant list contains duplicate user {0}")]
    Duplicate(i64),
    #[error("grant user {0} does not exist")]
    Missing(i64),
    #[error("grant user {0} is inactive")]
    Inactive(i64),
    #[error("grant user {0} is being retired")]
    Retiring(i64),
    #[error("CI environment approver {0} must be a human account")]
    BotApprover(i64),
}

/// Turn a shared validation error inside an `anyhow` chain into its stable
/// client-facing message. Database failures deliberately return `None`.
pub fn invalid_principal_message(error: &anyhow::Error) -> Option<String> {
    error
        .downcast_ref::<InvalidPrincipal>()
        .map(ToString::to_string)
}

fn unique_ids(ids: &[i64]) -> Result<Vec<i64>> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(ids.len());
    for &id in ids {
        if !seen.insert(id) {
            return Err(InvalidPrincipal::Duplicate(id).into());
        }
        unique.push(id);
    }
    Ok(unique)
}

async fn write_json_mirror(
    transaction: &DatabaseTransaction,
    target: Target,
    serialized: Option<String>,
) -> Result<()> {
    match target {
        Target::ProtectedBranch(id) => {
            protected_branch::Entity::update_many()
                .col_expr(
                    protected_branch::Column::AllowedPushUserIds,
                    Expr::value(serialized),
                )
                .filter(protected_branch::Column::Id.eq(id))
                .exec(transaction)
                .await
                .context("db: write protected branch grant mirror")?;
        }
        Target::ProtectedTag(id) => {
            protected_tag::Entity::update_many()
                .col_expr(
                    protected_tag::Column::AllowedUserIds,
                    Expr::value(serialized),
                )
                .filter(protected_tag::Column::Id.eq(id))
                .exec(transaction)
                .await
                .context("db: write protected tag grant mirror")?;
        }
        Target::CiEnvironment(id) => {
            ci_environment::Entity::update_many()
                .col_expr(
                    ci_environment::Column::AllowedApproverIds,
                    Expr::value(serialized),
                )
                .filter(ci_environment::Column::Id.eq(id))
                .exec(transaction)
                .await
                .context("db: write CI environment grant mirror")?;
        }
    }
    Ok(())
}

async fn validate_users(
    transaction: &DatabaseTransaction,
    held: &Principals,
    target: Target,
    ids: &[i64],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }

    // On PostgreSQL and MySQL the accounts are held since before the first write,
    // so that a retirement or a deletion cannot pass the validation and commit
    // before the grants are inserted. SQLite has none held; the mirror UPDATE
    // above has already made this transaction a writer there, which serializes
    // every competing retirement/delete write until commit.
    let read;
    let by_id = match &held.0 {
        Some(held) => held,
        None => {
            read = crate::namespace_locks::lock_accounts(transaction, ids.iter().copied())
                .await
                .context("db: read user grant principals")?;
            &read
        }
    };

    for id in ids {
        let Some(principal) = by_id.get(id) else {
            return Err(InvalidPrincipal::Missing(*id).into());
        };
        if principal.deleted_at.is_some() {
            return Err(InvalidPrincipal::Retiring(*id).into());
        }
        if !principal.is_active {
            return Err(InvalidPrincipal::Inactive(*id).into());
        }
        if matches!(target, Target::CiEnvironment(_)) && principal.is_bot() {
            return Err(InvalidPrincipal::BotApprover(*id).into());
        }
    }
    Ok(())
}

async fn delete_relational(transaction: &DatabaseTransaction, target: Target) -> Result<()> {
    match target {
        Target::ProtectedBranch(id) => {
            protected_branch_push_grant::Entity::delete_many()
                .filter(protected_branch_push_grant::Column::ProtectedBranchId.eq(id))
                .exec(transaction)
                .await
                .context("db: clear protected branch push grants")?;
        }
        Target::ProtectedTag(id) => {
            protected_tag_push_grant::Entity::delete_many()
                .filter(protected_tag_push_grant::Column::ProtectedTagId.eq(id))
                .exec(transaction)
                .await
                .context("db: clear protected tag push grants")?;
        }
        Target::CiEnvironment(id) => {
            ci_environment_approver_grant::Entity::delete_many()
                .filter(ci_environment_approver_grant::Column::EnvironmentId.eq(id))
                .exec(transaction)
                .await
                .context("db: clear CI environment approver grants")?;
        }
    }
    Ok(())
}

async fn insert_relational(
    transaction: &DatabaseTransaction,
    target: Target,
    ids: &[i64],
) -> Result<()> {
    for &user_id in ids {
        match target {
            Target::ProtectedBranch(protected_branch_id) => {
                protected_branch_push_grant::ActiveModel {
                    protected_branch_id: Set(protected_branch_id),
                    user_id: Set(user_id),
                }
                .insert(transaction)
                .await
                .context("db: insert protected branch push grant")?;
            }
            Target::ProtectedTag(protected_tag_id) => {
                protected_tag_push_grant::ActiveModel {
                    protected_tag_id: Set(protected_tag_id),
                    user_id: Set(user_id),
                }
                .insert(transaction)
                .await
                .context("db: insert protected tag push grant")?;
            }
            Target::CiEnvironment(environment_id) => {
                ci_environment_approver_grant::ActiveModel {
                    environment_id: Set(environment_id),
                    user_id: Set(user_id),
                }
                .insert(transaction)
                .await
                .context("db: insert CI environment approver grant")?;
            }
        }
    }
    Ok(())
}

/// The accounts a transaction holds, as they were when it locked them. `None` on
/// SQLite, see [`lock_principals`].
pub struct Principals(Option<HashMap<i64, user::Model>>);

/// Lock the accounts an allow-list is about to name, before `transaction` locks
/// anything but organizations.
///
/// Accounts come before the repository ([`crate::namespace_locks`]), and the
/// rule or environment that carries the list hangs on the repository: writing
/// it first left the transaction holding what a transfer or an account
/// deletion wants next, while it waited for an account they had
/// (card_3c856909f343). Whether the accounts may be listed is for [`replace`]
/// to say.
///
/// SQLite locks no rows and has to be written to before it is read, so there
/// is nothing to do there.
pub async fn lock_principals(transaction: &DatabaseTransaction, ids: &[i64]) -> Result<Principals> {
    if transaction.get_database_backend() == DatabaseBackend::Sqlite {
        return Ok(Principals(None));
    }
    let held = crate::namespace_locks::lock_accounts(transaction, ids.iter().copied()).await?;
    Ok(Principals(Some(held)))
}

/// Atomically replace one allow-list's JSON mirror and normalized FK rows.
///
/// Callers must own the transaction through commit, and `held` is what
/// [`lock_principals`] answered before they wrote anything in it: an account of `ids`
/// that is not among them counts as missing. Writing the mirror before
/// validation is intentional: it obtains SQLite's database writer lock. An
/// invalid principal rolls the mirror back with the rest of the transaction.
pub async fn replace(
    transaction: &DatabaseTransaction,
    held: &Principals,
    target: Target,
    ids: Option<&[i64]>,
) -> Result<()> {
    let configured = ids.is_some();
    let ids = match ids {
        Some(ids) => unique_ids(ids)?,
        None => Vec::new(),
    };
    let serialized = if configured {
        Some(serde_json::to_string(&ids).context("serialize user grant list")?)
    } else {
        None
    };

    write_json_mirror(transaction, target, serialized).await?;
    validate_users(transaction, held, target, &ids).await?;
    delete_relational(transaction, target).await?;
    insert_relational(transaction, target, &ids).await
}

async fn relational_ids(db: &impl sea_orm::ConnectionTrait, target: Target) -> Result<Vec<i64>> {
    let ids = match target {
        Target::ProtectedBranch(id) => protected_branch_push_grant::Entity::find()
            .select_only()
            .column(protected_branch_push_grant::Column::UserId)
            .filter(protected_branch_push_grant::Column::ProtectedBranchId.eq(id))
            .order_by_asc(protected_branch_push_grant::Column::UserId)
            .into_tuple()
            .all(db)
            .await
            .context("db: load protected branch push grants")?,
        Target::ProtectedTag(id) => protected_tag_push_grant::Entity::find()
            .select_only()
            .column(protected_tag_push_grant::Column::UserId)
            .filter(protected_tag_push_grant::Column::ProtectedTagId.eq(id))
            .order_by_asc(protected_tag_push_grant::Column::UserId)
            .into_tuple()
            .all(db)
            .await
            .context("db: load protected tag push grants")?,
        Target::CiEnvironment(id) => ci_environment_approver_grant::Entity::find()
            .select_only()
            .column(ci_environment_approver_grant::Column::UserId)
            .filter(ci_environment_approver_grant::Column::EnvironmentId.eq(id))
            .order_by_asc(ci_environment_approver_grant::Column::UserId)
            .into_tuple()
            .all(db)
            .await
            .context("db: load CI environment approver grants")?,
    };
    Ok(ids)
}

/// How many accounts the list of `target` names, a rule or an environment of
/// repository `repo_id`. None if it is not of that repository.
pub async fn stored_len(
    db: &impl sea_orm::ConnectionTrait,
    repo_id: i64,
    target: Target,
) -> Result<usize> {
    let in_repository = match target {
        Target::ProtectedBranch(id) => {
            protected_branch::Entity::find_by_id(id)
                .filter(protected_branch::Column::RepoId.eq(repo_id))
                .count(db)
                .await
        }
        Target::ProtectedTag(id) => {
            protected_tag::Entity::find_by_id(id)
                .filter(protected_tag::Column::RepoId.eq(repo_id))
                .count(db)
                .await
        }
        Target::CiEnvironment(id) => {
            ci_environment::Entity::find_by_id(id)
                .filter(ci_environment::Column::RepoId.eq(repo_id))
                .count(db)
                .await
        }
    }
    .with_context(|| format!("db: find the repository of a {}", target.label()))?;
    if in_repository == 0 {
        return Ok(0);
    }
    Ok(relational_ids(db, target).await?.len())
}

/// Load the normalized list and fail if its compatibility mirror drifted.
pub async fn load_verified(
    db: &impl sea_orm::ConnectionTrait,
    target: Target,
    json_mirror: Option<&str>,
) -> Result<Vec<i64>> {
    let relational = relational_ids(db, target).await?;
    let mirrored: Vec<i64> = match json_mirror {
        Some(json) => serde_json::from_str(json)
            .with_context(|| format!("stored {} JSON mirror is unreadable", target.label()))?,
        None => Vec::new(),
    };
    let mirrored: BTreeSet<_> = mirrored.into_iter().collect();
    let relational_set: BTreeSet<_> = relational.iter().copied().collect();
    if mirrored != relational_set {
        bail!(
            "stored {} JSON mirror disagrees with its relational grants",
            target.label()
        );
    }
    Ok(relational)
}
