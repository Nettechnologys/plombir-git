//! What is left in the database of repositories whose rows are gone.
//!
//! An account takes the rows of its repositories along (`repositories.owner_id`),
//! and with them everything that has a foreign key to a repository. Issues and
//! pull requests have none. The transaction that deletes the account names the
//! repositories in `repository_purges`; then [`delete_portion`] is called until
//! nothing is left, and [`finish`] takes the name off.

use anyhow::{Context, Result};
use sea_orm::sea_query::Query;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Select,
};

use crate::entities::{
    issue, issue_comment, notification, pull_request, repository, repository_purge, review_comment,
};

/// How many names go in one statement.
const NAMES_AT_ONCE: usize = 500;

/// Name the repositories that are about to go with the account `owner_id`, in
/// the transaction that deletes it.
pub(crate) async fn record_of_account(
    transaction: &DatabaseTransaction,
    owner_id: i64,
) -> Result<()> {
    let repositories: Vec<i64> = repository::Entity::find()
        .select_only()
        .column(repository::Column::Id)
        .filter(repository::Column::OwnerId.eq(owner_id))
        .order_by_asc(repository::Column::Id)
        .into_tuple()
        .all(transaction)
        .await
        .context("db: list the repositories that go with an account")?;
    let created_at = chrono::Utc::now();
    for names in repositories.chunks(NAMES_AT_ONCE) {
        repository_purge::Entity::insert_many(names.iter().map(|repo_id| {
            repository_purge::ActiveModel {
                repo_id: Set(*repo_id),
                created_at: Set(created_at),
            }
        }))
        .exec_without_returning(transaction)
        .await
        .context("db: name the repositories that go with an account")?;
    }
    Ok(())
}

/// The repositories something may be left of, the longest waiting first.
pub async fn pending(db: &DatabaseConnection) -> Result<Vec<i64>> {
    repository_purge::Entity::find()
        .select_only()
        .column(repository_purge::Column::RepoId)
        .order_by_asc(repository_purge::Column::CreatedAt)
        .order_by_asc(repository_purge::Column::RepoId)
        .into_tuple()
        .all(db)
        .await
        .context("db: list the repositories to purge")
}

/// Delete up to `limit` rows of one kind that `repo_id` left, and say whether
/// there may be more.
///
/// Comments go before what they were written on: that takes the rest along by
/// foreign key — labels, reviews, reactions, logged time — and one issue with a
/// long discussion would be one long transaction.
///
/// Each portion is a statement of its own. Two callers at once do no harm.
pub async fn delete_portion(db: &DatabaseConnection, repo_id: i64, limit: u64) -> Result<bool> {
    let issues = Query::select()
        .column(issue::Column::Id)
        .from(issue::Entity)
        .and_where(issue::Column::RepoId.eq(repo_id))
        .to_owned();
    let pulls = Query::select()
        .column(pull_request::Column::Id)
        .from(pull_request::Entity)
        .and_where(pull_request::Column::RepoId.eq(repo_id))
        .to_owned();

    let comments =
        issue_comment::Entity::find().filter(issue_comment::Column::IssueId.in_subquery(issues));
    if delete_some(db, comments, issue_comment::Column::Id, limit).await? {
        return Ok(true);
    }
    let issues = issue::Entity::find().filter(issue::Column::RepoId.eq(repo_id));
    if delete_some(db, issues, issue::Column::Id, limit).await? {
        return Ok(true);
    }
    let remarks =
        review_comment::Entity::find().filter(review_comment::Column::PrId.in_subquery(pulls));
    if delete_some(db, remarks, review_comment::Column::Id, limit).await? {
        return Ok(true);
    }
    let pulls = pull_request::Entity::find().filter(pull_request::Column::RepoId.eq(repo_id));
    if delete_some(db, pulls, pull_request::Column::Id, limit).await? {
        return Ok(true);
    }
    // They quote the titles of the threads, and open a page that is not there.
    let notifications = notification::Entity::find()
        .filter(notification::Column::RepoId.eq(repo_id))
        .filter(notification::Column::SubjectId.is_not_null());
    delete_some(db, notifications, notification::Column::Id, limit).await
}

async fn delete_some<E: EntityTrait>(
    db: &DatabaseConnection,
    these: Select<E>,
    id: E::Column,
    limit: u64,
) -> Result<bool> {
    let ids: Vec<i64> = these
        .select_only()
        .column(id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
        .context("db: list what a deleted repository left")?;
    if ids.is_empty() {
        return Ok(false);
    }
    let ids = &ids;
    crate::contention::retry_transaction("delete what a repository left", || async move {
        E::delete_many()
            .filter(id.is_in(ids.iter().copied()))
            .exec(db)
            .await
            .context("db: delete what a repository left")?;
        Ok(())
    })
    .await?;
    Ok(true)
}

/// Nothing is left of `repo_id`.
pub async fn finish(db: &DatabaseConnection, repo_id: i64) -> Result<()> {
    repository_purge::Entity::delete_by_id(repo_id)
        .exec(db)
        .await
        .context("db: finish the purge of a repository")?;
    Ok(())
}
