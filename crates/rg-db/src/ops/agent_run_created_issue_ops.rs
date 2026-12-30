//! Database operations for issues created by agent runs (card_ea30e1eef818).

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::agent_run_created_issue::{ActiveModel, Column, Entity, Model};

/// Record that attempt `attempt_id` of run `run_id` created `issue_id`.
///
/// Called inside the issue-creation transaction after locking `agent_runs` and
/// verifying [`count_for_run_locked`] is below the profile's limit.
pub async fn record(
    tx: &impl ConnectionTrait,
    run_id: i64,
    attempt_id: i64,
    issue_id: i64,
) -> Result<Model> {
    ActiveModel {
        run_id: Set(run_id),
        attempt_id: Set(attempt_id),
        issue_id: Set(Some(issue_id)),
        ..Default::default()
    }
    .insert(tx)
    .await
    .context("db: record an issue created by an agent run")
}

/// Issues created by run `run_id`, oldest first, read with a locking read so
/// MySQL/MariaDB REPEATABLE READ always sees rows committed by concurrent
/// transactions after this transaction began.
pub async fn list_for_run_locked(tx: &impl ConnectionTrait, run_id: i64) -> Result<Vec<Model>> {
    Entity::find()
        .filter(Column::RunId.eq(run_id))
        .order_by_asc(Column::Id)
        .lock_exclusive()
        .all(tx)
        .await
        .context("db: list issues created by an agent run")
}

/// Number of issues created by run `run_id`, read with a locking read so
/// MySQL/MariaDB REPEATABLE READ cannot observe a stale snapshot.
pub async fn count_for_run_locked(tx: &impl ConnectionTrait, run_id: i64) -> Result<i64> {
    let ids: Vec<i64> = Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::RunId.eq(run_id))
        .lock_exclusive()
        .into_tuple()
        .all(tx)
        .await
        .context("db: count issues created by an agent run")?;
    Ok(ids.len() as i64)
}

/// All issues created by each of `run_ids`, oldest first.
pub async fn by_runs(db: &impl ConnectionTrait, run_ids: &[i64]) -> Result<Vec<Model>> {
    if run_ids.is_empty() {
        return Ok(Vec::new());
    }
    Entity::find()
        .filter(Column::RunId.is_in(run_ids.iter().copied()))
        .order_by_asc(Column::Id)
        .all(db)
        .await
        .context("db: list issues created by agent runs")
}
