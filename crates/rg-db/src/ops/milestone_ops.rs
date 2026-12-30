//! Database operations for milestones.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::milestone::{
    self, ActiveModel, Entity as MilestoneEntity, Model as Milestone,
};
use crate::entities::{issue, pull_request};
use crate::far_date::FarDate;

/// Open and closed work items (issues and pull requests combined, matching
/// GitHub) belonging to one milestone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MilestoneCounts {
    pub open_issues: i64,
    pub closed_issues: i64,
}

/// Maximum number of milestone IDs grouped into one `IN (...)` batch.
const COUNTS_CHUNK_SIZE: usize = 500;

/// Build the single SQL statement that counts open and closed issues and pull
/// requests for `milestone_ids` in `repo_id`.
///
/// Each branch aggregates its own table by `milestone_id` so the `UNION ALL`
/// produces at most two rows per milestone, with no outer derived-table sort.
/// Pull requests in `merging` are still open (unfinished); `merged` and
/// `closed` pull requests count as closed. `COUNT(CASE ...)` yields a native
/// 64-bit integer on SQLite, PostgreSQL, and MySQL alike without dialect casts.
pub fn counts_statement(backend: DbBackend, repo_id: i64, milestone_ids: &[i64]) -> Statement {
    assert!(
        !milestone_ids.is_empty(),
        "milestone_ops::counts_statement requires at least one milestone id"
    );
    let id_list = milestone_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT milestone_id, \
                COUNT(CASE WHEN state = 'open' THEN 1 END) AS open_count, \
                COUNT(CASE WHEN state = 'closed' THEN 1 END) AS closed_count \
         FROM issues \
         WHERE repo_id = ? AND milestone_id IN ({id_list}) \
         GROUP BY milestone_id \
         UNION ALL \
         SELECT milestone_id, \
                COUNT(CASE WHEN state IN ('open', 'merging') THEN 1 END) AS open_count, \
                COUNT(CASE WHEN state IN ('closed', 'merged') THEN 1 END) AS closed_count \
         FROM pull_requests \
         WHERE repo_id = ? AND milestone_id IN ({id_list}) \
         GROUP BY milestone_id"
    );
    Statement::from_sql_and_values(
        backend,
        crate::prepare_sql(backend, &sql),
        vec![repo_id.into(), repo_id.into()],
    )
}

/// Count open and closed issues + pull requests for all `milestone_ids` of
/// `repo_id` in one query (chunked only past [`COUNTS_CHUNK_SIZE`]).
///
/// Milestones with no items are absent from the returned map and default to
/// zero.
pub async fn counts_by_milestone_ids(
    db: &DatabaseConnection,
    repo_id: i64,
    milestone_ids: &[i64],
) -> Result<HashMap<i64, MilestoneCounts>> {
    let mut ids: Vec<i64> = milestone_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let backend = db.get_database_backend();
    let mut counts: HashMap<i64, MilestoneCounts> = HashMap::new();
    for chunk in ids.chunks(COUNTS_CHUNK_SIZE) {
        let rows = db
            .query_all_raw(counts_statement(backend, repo_id, chunk))
            .await
            .context("db: count open and closed items per milestone")?;
        for row in rows {
            let milestone_id: i64 = row
                .try_get_by_index(0)
                .context("db: decode milestone_id for milestone counts")?;
            let open_count: i64 = row
                .try_get_by_index(1)
                .context("db: decode open_count for milestone counts")?;
            let closed_count: i64 = row
                .try_get_by_index(2)
                .context("db: decode closed_count for milestone counts")?;
            let entry = counts.entry(milestone_id).or_default();
            entry.open_issues += open_count;
            entry.closed_issues += closed_count;
        }
    }
    Ok(counts)
}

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
        update = update.col_expr(
            milestone::Column::DueDate,
            Expr::value(due_date.map(FarDate::from)),
        );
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

/// Keep a milestone from being deleted until `tx` ends, for whoever is about
/// to put something into it. `Ok(false)`: there is none to put it into.
///
/// Has to be the first thing `tx` does, unless it takes the repository. A
/// delete takes the milestone's row before the rows that name it, and so must
/// everybody else, or the two wait for each other; and a write is what a
/// transaction may begin with on SQLite and still wait for the writer before it.
pub async fn hold(tx: &DatabaseTransaction, id: i64) -> Result<bool> {
    MilestoneEntity::update_many()
        .col_expr(
            milestone::Column::UpdatedAt,
            Expr::col(milestone::Column::UpdatedAt),
        )
        .filter(milestone::Column::Id.eq(id))
        .exec(tx)
        .await
        .context("db: lock milestone")?;
    // Locking read (`SELECT … FOR UPDATE` on PostgreSQL/MySQL/MariaDB): forces
    // a current read even when an earlier check inside `tx` (such as
    // `lock_repo_and_require_write`) already started InnoDB's REPEATABLE READ
    // snapshot before this row lock was acquired.
    let found = MilestoneEntity::find_by_id(id)
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: find locked milestone")?;
    Ok(found.is_some())
}

/// [`hold`], also confirming the milestone belongs to `repo_id`.
pub async fn hold_in_repo(tx: &DatabaseTransaction, repo_id: i64, id: i64) -> Result<bool> {
    MilestoneEntity::update_many()
        .col_expr(
            milestone::Column::UpdatedAt,
            Expr::col(milestone::Column::UpdatedAt),
        )
        .filter(milestone::Column::Id.eq(id))
        .filter(milestone::Column::RepoId.eq(repo_id))
        .exec(tx)
        .await
        .context("db: lock milestone in repository")?;
    let found = MilestoneEntity::find_by_id(id)
        .filter(milestone::Column::RepoId.eq(repo_id))
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: find locked milestone in repository")?;
    Ok(found.is_some())
}

/// Delete a milestone by id, and take its issues and pull requests out of it.
/// `Ok(false)` means no such row.
///
/// The caller's scope lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
///
/// Nothing in the schema clears the columns that name a milestone, so they are
/// cleared here, in the same transaction (card_b4d057ac5a87).
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("delete a milestone", || async {
        let txn = db.begin().await.context("db: begin milestone delete")?;
        let deleted = MilestoneEntity::delete_by_id(id)
            .exec(&txn)
            .await
            .context("db: delete milestone")?;
        if deleted.rows_affected == 0 {
            txn.rollback()
                .await
                .context("db: roll back milestone delete")?;
            return Ok(false);
        }
        issue::Entity::update_many()
            .col_expr(issue::Column::MilestoneId, Expr::value(Option::<i64>::None))
            .filter(issue::Column::MilestoneId.eq(id))
            .exec(&txn)
            .await
            .context("db: take issues out of a deleted milestone")?;
        pull_request::Entity::update_many()
            .col_expr(
                pull_request::Column::MilestoneId,
                Expr::value(Option::<i64>::None),
            )
            .filter(pull_request::Column::MilestoneId.eq(id))
            .exec(&txn)
            .await
            .context("db: take pull requests out of a deleted milestone")?;
        txn.commit().await.context("db: commit milestone delete")?;
        Ok(true)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "at least one milestone id")]
    fn counts_statement_rejects_empty_milestone_ids() {
        let _ = counts_statement(DbBackend::Sqlite, 1, &[]);
    }
}
