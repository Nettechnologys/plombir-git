//! Database operations for the record of who pushed a branch.

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::branch_push::{self, Entity as PushEntity, Model as BranchPush};
use crate::exact;

/// Commits asked about in one statement. SQLite binds at most 32766 values,
/// and a pull request may carry more commits than that.
const COMMITS_PER_QUERY: usize = 1000;

/// Record that `pusher_id` is about to leave `ref_name` of the repository at
/// `new_sha`.
///
/// `pusher_owner_id` is whose bot the pusher is, or who added the deploy key: once
/// either is deleted, nothing else says it.
pub async fn record(
    db: &impl ConnectionTrait,
    repository_id: i64,
    ref_name: &str,
    new_sha: &str,
    pusher_id: Option<i64>,
    pusher_owner_id: Option<i64>,
    agent_run_attempt_id: Option<i64>,
) -> Result<BranchPush> {
    branch_push::ActiveModel {
        id: NotSet,
        repository_id: Set(repository_id),
        ref_name: Set(ref_name.to_owned()),
        new_sha: Set(new_sha.to_owned()),
        pusher_id: Set(pusher_id),
        pusher_owner_id: Set(pusher_owner_id),
        agent_run_attempt_id: Set(agent_run_attempt_id),
        created_at: Set(chrono::Utc::now()),
    }
    .insert(db)
    .await
    .context("db: record a branch push")
}

/// Every recorded push that left a branch of one of `repository_ids` at one of
/// `commits`, whichever branch it was.
pub async fn list_of_commits(
    db: &impl ConnectionTrait,
    repository_ids: &[i64],
    commits: &[String],
) -> Result<Vec<BranchPush>> {
    let mut pushes = Vec::new();
    for commits in commits.chunks(COMMITS_PER_QUERY) {
        pushes.extend(
            PushEntity::find()
                .filter(branch_push::Column::RepositoryId.is_in(repository_ids.iter().copied()))
                .filter(branch_push::Column::NewSha.is_in(commits))
                .all(db)
                .await
                .context("db: list the pushes of commits")?,
        );
    }
    Ok(pushes)
}

/// The last recorded push that left `ref_name` of the repository at `new_sha`.
pub async fn latest_of_branch_at(
    db: &impl ConnectionTrait,
    repository_id: i64,
    ref_name: &str,
    new_sha: &str,
) -> Result<Option<BranchPush>> {
    PushEntity::find()
        .filter(branch_push::Column::RepositoryId.eq(repository_id))
        .filter(branch_push::Column::NewSha.eq(new_sha))
        .filter(exact::eq(
            db.get_database_backend(),
            branch_push::Column::RefName,
            ref_name,
        ))
        .order_by_desc(branch_push::Column::Id)
        .one(db)
        .await
        .context("db: find who left a branch at a commit")
}
