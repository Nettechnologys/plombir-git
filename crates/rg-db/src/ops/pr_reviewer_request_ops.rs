//! Database operations for requested pull-request reviewers.

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::pr_reviewer_request::{
    self, ActiveModel, Entity as RequestEntity, Model as ReviewerRequest,
};

pub async fn list_by_pr(db: &DatabaseConnection, pr_id: i64) -> Result<Vec<ReviewerRequest>> {
    RequestEntity::find()
        .filter(pr_reviewer_request::Column::PrId.eq(pr_id))
        .order_by_asc(pr_reviewer_request::Column::CreatedAt)
        .all(db)
        .await
        .context("db: list requested reviewers")
}

pub async fn find(
    db: &DatabaseConnection,
    pr_id: i64,
    reviewer_id: i64,
) -> Result<Option<ReviewerRequest>> {
    RequestEntity::find()
        .filter(pr_reviewer_request::Column::PrId.eq(pr_id))
        .filter(pr_reviewer_request::Column::ReviewerId.eq(reviewer_id))
        .one(db)
        .await
        .context("db: find requested reviewer")
}

/// [`create`] as the first write of `transaction`, which goes on to record it in the
/// timeline of the pull request.
///
/// Both rows name what they belong to, and MySQL locks what a new row names. The
/// repository is therefore taken before the pull request, as the deletion of a pull
/// request does ([`crate::namespace_locks`]).
pub async fn request(
    transaction: &DatabaseTransaction,
    repo_id: i64,
    model: ActiveModel,
) -> Result<ReviewerRequest> {
    super::administration_ops::lock_repository(transaction, repo_id).await?;
    create(transaction, model).await
}

pub async fn create<C: ConnectionTrait>(db: &C, model: ActiveModel) -> Result<ReviewerRequest> {
    model.insert(db).await.context("db: request reviewer")
}

pub async fn delete<C: ConnectionTrait>(db: &C, pr_id: i64, reviewer_id: i64) -> Result<u64> {
    let result = RequestEntity::delete_many()
        .filter(pr_reviewer_request::Column::PrId.eq(pr_id))
        .filter(pr_reviewer_request::Column::ReviewerId.eq(reviewer_id))
        .exec(db)
        .await
        .context("db: remove requested reviewer")?;
    Ok(result.rows_affected)
}
