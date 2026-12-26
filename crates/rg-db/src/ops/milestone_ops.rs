//! Database operations for milestones.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::milestone::{
    self, ActiveModel, Entity as MilestoneEntity, Model as Milestone,
};

/// Find a milestone by id.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Milestone>> {
    MilestoneEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find milestone by id")
}

/// List milestones for a repo.
pub async fn list_by_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
) -> Result<Vec<Milestone>> {
    let mut query = MilestoneEntity::find().filter(milestone::Column::RepoId.eq(repo_id));
    if let Some(s) = state {
        query = query.filter(milestone::Column::State.eq(s));
    }
    query
        .order_by_asc(milestone::Column::CreatedAt)
        .all(db)
        .await
        .context("db: list milestones by repo")
}

/// Create a new milestone.
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<Milestone> {
    model.insert(db).await.context("db: create milestone")
}

/// A milestone as an update left it.
#[derive(Clone, Debug, PartialEq)]
pub struct MilestoneUpdate {
    pub milestone: Milestone,
    /// This update moved it to a different state. Of two requests that close
    /// one milestone together, one says so.
    pub state_changed: bool,
}

/// Update a milestone.
///
/// The HTTP layer reads the row first to anchor its global id to a repository.
/// A delete between that read and this write is therefore a normal `None`, not
/// a backend-shaped `RecordNotUpdated` error.
///
/// The state is written by a statement of its own that matches only a row in
/// another state: its row count is the one answer to "who closed it" that does
/// not depend on what the caller read earlier.
pub async fn update(
    db: &DatabaseConnection,
    id: i64,
    title: Option<String>,
    description: Option<Option<String>>,
    state: Option<String>,
    due_date: Option<Option<chrono::DateTime<chrono::Utc>>>,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<MilestoneUpdate>> {
    let mut update = MilestoneEntity::update_many()
        .col_expr(milestone::Column::UpdatedAt, Expr::value(updated_at));
    if let Some(title) = title {
        update = update.col_expr(milestone::Column::Title, Expr::value(title));
    }
    if let Some(description) = description {
        update = update.col_expr(milestone::Column::Description, Expr::value(description));
    }
    if let Some(due_date) = due_date {
        update = update.col_expr(milestone::Column::DueDate, Expr::value(due_date));
    }

    let txn = db.begin().await.context("db: begin milestone update")?;
    update
        .filter(milestone::Column::Id.eq(id))
        .exec(&txn)
        .await
        .context("db: update milestone")?;
    let state_changed = match state {
        Some(state) => {
            let written = MilestoneEntity::update_many()
                .col_expr(milestone::Column::State, Expr::value(state.clone()))
                .filter(milestone::Column::Id.eq(id))
                .filter(milestone::Column::State.ne(state))
                .exec(&txn)
                .await
                .context("db: update milestone state")?;
            written.rows_affected > 0
        }
        None => false,
    };
    let milestone = MilestoneEntity::find_by_id(id)
        .one(&txn)
        .await
        .context("db: read updated milestone")?;
    txn.commit().await.context("db: commit milestone update")?;
    Ok(milestone.map(|milestone| MilestoneUpdate {
        milestone,
        state_changed,
    }))
}

/// Delete a milestone by id. `Ok(false)` means no such row.
///
/// The caller's scope lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let result = MilestoneEntity::delete_by_id(id)
        .exec(db)
        .await
        .context("db: delete milestone")?;
    Ok(result.rows_affected > 0)
}
