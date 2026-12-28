//! Database operations for protected branches.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::protected_branch::{
    self, ActiveModel, Entity as PbEntity, Model as ProtectedBranch,
};
use crate::entities::repository;
use crate::exact;
use crate::user_grants::{self, Target};

/// A branch rule paired with the normalized, mirror-verified push allow-list.
#[derive(Clone, Debug)]
pub struct Rule {
    pub protection: ProtectedBranch,
    pub allowed_push_user_ids: Vec<i64>,
}

async fn with_grants(db: &impl ConnectionTrait, protection: ProtectedBranch) -> Result<Rule> {
    let allowed_push_user_ids = user_grants::load_verified(
        db,
        Target::ProtectedBranch(protection.id),
        protection.allowed_push_user_ids.as_deref(),
    )
    .await?;
    Ok(Rule {
        protection,
        allowed_push_user_ids,
    })
}

/// Find a protected branch rule by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<ProtectedBranch>> {
    PbEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find protected branch by id")
}

/// Find a protected branch rule by repo and branch name.
pub async fn find_by_repo_and_branch(
    db: &DatabaseConnection,
    repo_id: i64,
    branch_name: &str,
) -> Result<Option<ProtectedBranch>> {
    PbEntity::find()
        .filter(protected_branch::Column::RepoId.eq(repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            protected_branch::Column::BranchName,
            branch_name,
        ))
        .one(db)
        .await
        .context("db: find protected branch by repo and branch")
}

// `find_rule_by_repo_and_branch` used to live here. Its one caller was
// `branch_protection::service::check_push_allowed`, the drifted second copy of
// the push gate; the live path loads every rule of the repository at once
// through `list_rules_by_repo`, because a push carries many refs
// (card_ab36709fa0c7).

/// List all protected branch rules for a repo.
pub async fn list_by_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<ProtectedBranch>> {
    PbEntity::find()
        .filter(protected_branch::Column::RepoId.eq(repo_id))
        .order_by_asc(protected_branch::Column::BranchName)
        .all(db)
        .await
        .context("db: list protected branches by repo")
}

/// The rules of live repositories that ask for approvals or status checks and not
/// for a pull request, each with its repository, in the order of both.
pub async fn list_without_pull_request(
    db: &DatabaseConnection,
) -> Result<Vec<(ProtectedBranch, repository::Model)>> {
    let rules = PbEntity::find()
        .find_also_related(repository::Entity)
        .filter(protected_branch::Column::RequirePr.eq(false))
        .filter(
            Condition::any()
                .add(protected_branch::Column::RequireApproval.eq(true))
                .add(protected_branch::Column::RequireStatusCheck.eq(true)),
        )
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_asc(protected_branch::Column::RepoId)
        .order_by_asc(protected_branch::Column::BranchName)
        .all(db)
        .await
        .context("db: list protected branches without a pull request")?;
    Ok(rules
        .into_iter()
        .filter_map(|(rule, repo)| Some((rule, repo?)))
        .collect())
}

/// List branch rules with normalized allow-lists, failing on mirror drift.
pub async fn list_rules_by_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<Rule>> {
    let protections = list_by_repo(db, repo_id).await?;
    let mut rules = Vec::with_capacity(protections.len());
    for protection in protections {
        rules.push(with_grants(db, protection).await?);
    }
    Ok(rules)
}

/// Create a rule and both allow-list representations in one transaction, for `by`, an
/// administrator of the repository. So are the update and the delete.
pub async fn create_with_push_grants(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: ActiveModel,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<ProtectedBranch> {
    crate::contention::retry_transaction("create a branch rule", || {
        create_with_push_grants_once(db, by, model.clone(), allowed_push_user_ids.clone())
    })
    .await
}

async fn create_with_push_grants_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: ActiveModel,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<ProtectedBranch> {
    let transaction =
        super::administration_ops::begin_in_repository(db, *model.repo_id.as_ref(), by).await?;
    let result: Result<ProtectedBranch> = async {
        user_grants::lock_principals(
            &transaction,
            allowed_push_user_ids.as_deref().unwrap_or_default(),
        )
        .await?;
        let created = model
            .insert(&transaction)
            .await
            .context("db: create protected branch")?;
        user_grants::replace(
            &transaction,
            Target::ProtectedBranch(created.id),
            allowed_push_user_ids.as_deref(),
        )
        .await?;
        PbEntity::find_by_id(created.id)
            .one(&transaction)
            .await
            .context("db: reload protected branch after grant write")?
            .context("db: protected branch disappeared during grant write")
    }
    .await;
    match result {
        Ok(created) => {
            super::security_notification_ops::repo_event(
                &transaction,
                created.repo_id,
                crate::notification::Event::CiSecurityChanged,
                "branch_protection_created",
                &[],
            )
            .await?;
            transaction
                .commit()
                .await
                .context("db: commit protected branch grant write")?;
            Ok(created)
        }
        Err(error) => {
            if let Err(rollback_error) = transaction.rollback().await {
                return Err(error).context(format!(
                    "db: roll back protected branch grant write: {rollback_error}"
                ));
            }
            Err(error)
        }
    }
}

/// Update a repository-anchored rule and, when supplied, replace both
/// allow-list representations.
///
/// The service's repository-scoped read is a separate statement, so a DELETE
/// can win before this transaction starts. `None` is that ordinary absent
/// outcome. The explicit `(id, repo_id)` predicate keeps the write anchored to
/// the repository the caller was authorized for instead of trusting a stale
/// active model.
pub async fn update_with_push_grants(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: ProtectedBranch,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<Option<ProtectedBranch>> {
    crate::contention::retry_transaction("update a branch rule", || {
        update_with_push_grants_once(db, by, model.clone(), allowed_push_user_ids.clone())
    })
    .await
}

async fn update_with_push_grants_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: ProtectedBranch,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<Option<ProtectedBranch>> {
    let id = model.id;
    let repo_id = model.repo_id;
    let transaction = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
    user_grants::lock_principals(
        &transaction,
        allowed_push_user_ids.as_deref().unwrap_or_default(),
    )
    .await?;
    PbEntity::update_many()
        .col_expr(
            protected_branch::Column::UpdatedAt,
            Expr::col(protected_branch::Column::UpdatedAt).into(),
        )
        .filter(protected_branch::Column::Id.eq(id))
        .exec(&transaction)
        .await?;
    let previous = PbEntity::find_by_id(id).one(&transaction).await?;
    let result: Result<Option<ProtectedBranch>> = async {
        let update = PbEntity::update_many()
            .col_expr(
                protected_branch::Column::BranchName,
                Expr::value(model.branch_name),
            )
            .col_expr(
                protected_branch::Column::RequirePr,
                Expr::value(model.require_pr),
            )
            .col_expr(
                protected_branch::Column::RequireStatusCheck,
                Expr::value(model.require_status_check),
            )
            .col_expr(
                protected_branch::Column::RequiredStatusChecks,
                Expr::value(model.required_status_checks),
            )
            .col_expr(
                protected_branch::Column::RequireApproval,
                Expr::value(model.require_approval),
            )
            .col_expr(
                protected_branch::Column::RequiredApprovals,
                Expr::value(model.required_approvals),
            )
            .col_expr(
                protected_branch::Column::AllowForcePush,
                Expr::value(model.allow_force_push),
            )
            .col_expr(
                protected_branch::Column::RequireSignedCommits,
                Expr::value(model.require_signed_commits),
            )
            .col_expr(
                protected_branch::Column::UpdatedAt,
                Expr::value(model.updated_at),
            )
            .filter(protected_branch::Column::Id.eq(id))
            .filter(protected_branch::Column::RepoId.eq(repo_id))
            .exec(&transaction)
            .await
            .context("db: update protected branch")?;

        match update.rows_affected {
            // MySQL may report zero for a no-op UPDATE. Re-read inside this
            // transaction before classifying zero as a winning DELETE.
            0 => {
                let still_exists = PbEntity::find()
                    .filter(protected_branch::Column::Id.eq(id))
                    .filter(protected_branch::Column::RepoId.eq(repo_id))
                    .one(&transaction)
                    .await
                    .context("db: verify zero-row protected branch update")?;
                if still_exists.is_none() {
                    return Ok(None);
                }
            }
            1 => {}
            rows => anyhow::bail!(
                "db: protected branch update affected {rows} rows for id {id} in repo {repo_id}"
            ),
        }

        if let Some(ids) = allowed_push_user_ids.as_deref() {
            user_grants::replace(&transaction, Target::ProtectedBranch(id), Some(ids)).await?;
        }
        let updated = PbEntity::find()
            .filter(protected_branch::Column::Id.eq(id))
            .filter(protected_branch::Column::RepoId.eq(repo_id))
            .one(&transaction)
            .await
            .context("db: reload protected branch after grant update")?
            .context("db: protected branch disappeared during grant update")?;
        Ok(Some(updated))
    }
    .await;
    match result {
        Ok(Some(updated)) => {
            {
                let current = &updated;
                let changed = previous.as_ref().is_none_or(|old| {
                    let mut current = current.clone();
                    current.updated_at = old.updated_at;
                    &current != old
                });
                if changed {
                    super::security_notification_ops::repo_event(
                        &transaction,
                        current.repo_id,
                        crate::notification::Event::CiSecurityChanged,
                        "branch_protection_updated",
                        &[],
                    )
                    .await?;
                }
            }
            transaction
                .commit()
                .await
                .context("db: commit protected branch grant update")?;
            Ok(Some(updated))
        }
        Ok(None) => {
            transaction
                .rollback()
                .await
                .context("db: roll back absent protected branch grant update")?;
            Ok(None)
        }
        Err(error) => {
            if let Err(rollback_error) = transaction.rollback().await {
                return Err(error).context(format!(
                    "db: roll back protected branch grant update: {rollback_error}"
                ));
            }
            Err(error)
        }
    }
}

/// Delete a protected branch rule by ID. `Ok(false)` means no such row.
///
/// The caller's scope lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_by_id(db: &DatabaseConnection, by: Option<i64>, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("delete a branch rule", || delete_by_id_once(db, by, id))
        .await
}

async fn delete_by_id_once(db: &DatabaseConnection, by: Option<i64>, id: i64) -> Result<bool> {
    let Some(rule) = find_by_id(db, id).await? else {
        return Ok(false);
    };
    let transaction = super::administration_ops::begin_in_repository(db, rule.repo_id, by).await?;
    PbEntity::update_many()
        .col_expr(
            protected_branch::Column::UpdatedAt,
            Expr::col(protected_branch::Column::UpdatedAt).into(),
        )
        .filter(protected_branch::Column::Id.eq(id))
        .exec(&transaction)
        .await?;
    let previous = PbEntity::find_by_id(id).one(&transaction).await?;
    let result = PbEntity::delete_by_id(id).exec(&transaction).await?;
    if let Some(previous) = previous.filter(|_| result.rows_affected > 0) {
        super::security_notification_ops::repo_event(
            &transaction,
            previous.repo_id,
            crate::notification::Event::CiSecurityChanged,
            "branch_protection_deleted",
            &[],
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(result.rows_affected > 0)
}
