//! The queue of a `concurrency.group` (card_e7e839ab9027).
//!
//! A group runs one pipeline at a time. The one with the lowest id among its
//! active pipelines holds the group; any other waits until every pipeline
//! before it has finished. Nothing records that: it follows from the rows, so
//! there is no wake-up to lose and nothing to repair after a restart. It holds
//! because a finished pipeline never becomes active again — a retry is a new
//! one — and because ids are given out under the group's lock
//! ([`acquire_pipeline_concurrency_lock`](super::pipeline_ops::acquire_pipeline_concurrency_lock)):
//! a pipeline whose turn has come keeps it.
//!
//! The rows know when a pipeline has finished, not whether what it started has
//! stopped: a canceled one may have left a container or a process at work. The
//! embedded runner looks for those before it begins ([`finished_ahead_of`]).
//!
//! Two pipelines are of one group when they have one
//! [`concurrency_key`](crate::concurrency_key::concurrency_key). Everything here
//! and the group's lock compare that key; the name is what people read.
//!
//! As on GitHub, one pipeline waits at most: a newer one takes the place of
//! the one that waited, which is cancelled and says why.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};
use sea_orm::sea_query::{Alias, Expr, Query, SimpleExpr};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::entities::pipeline;
use crate::ops::pipeline_ops::{self, ACTIVE_WORK_STATUSES};

/// The condition, on a row of `pipelines`, that no earlier pipeline of its
/// group is active. A pipeline without a group always meets it.
pub(crate) fn has_its_turn() -> SimpleExpr {
    let earlier = Alias::new("earlier");
    let mut ahead = Query::select();
    ahead
        .column((earlier.clone(), pipeline::Column::Id))
        .from_as(pipeline::Entity, earlier.clone())
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::RepoId))
                .equals((pipeline::Entity, pipeline::Column::RepoId)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::ConcurrencyKey))
                .equals((pipeline::Entity, pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::Id))
                .lt(Expr::col((pipeline::Entity, pipeline::Column::Id))),
        )
        .and_where(Expr::col((earlier, pipeline::Column::Status)).is_in(ACTIVE_WORK_STATUSES));
    Expr::exists(ahead).not()
}

/// For each of `pipelines` that waits for its group, the pipeline that holds
/// the group.
pub async fn waits_for(
    db: &impl ConnectionTrait,
    pipelines: &[pipeline::Model],
) -> Result<HashMap<i64, i64>> {
    let waiting: Vec<(&pipeline::Model, &str)> = pipelines
        .iter()
        .filter(|pipeline| pipeline_ops::is_active_pipeline_work(&pipeline.status))
        .filter_map(|pipeline| Some((pipeline, pipeline.concurrency_key.as_deref()?)))
        .collect();
    if waiting.is_empty() {
        return Ok(HashMap::new());
    }
    let repos: BTreeSet<i64> = waiting.iter().map(|(row, _)| row.repo_id).collect();
    let keys: BTreeSet<&str> = waiting.iter().map(|(_, key)| *key).collect();
    let active: Vec<(i64, i64, Option<String>)> = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .column(pipeline::Column::RepoId)
        .column(pipeline::Column::ConcurrencyKey)
        .filter(pipeline::Column::RepoId.is_in(repos))
        .filter(pipeline::Column::ConcurrencyKey.is_in(keys))
        .filter(pipeline::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .into_tuple()
        .all(db)
        .await
        .context("db: find the pipelines that hold a concurrency group")?;
    Ok(waiting
        .into_iter()
        .filter_map(|(row, key)| {
            active
                .iter()
                .filter(|(id, repo_id, held)| {
                    *id < row.id && *repo_id == row.repo_id && held.as_deref() == Some(key)
                })
                .map(|(id, _, _)| *id)
                .min()
                .map(|holder| (row.id, holder))
        })
        .collect())
}

/// Those of `candidates` that come before `pipeline` in its group and have
/// finished.
///
/// For the rows they hold nothing up any more. Whether something they started is
/// still at work is not in the database.
pub async fn finished_ahead_of(
    db: &impl ConnectionTrait,
    pipeline: &pipeline::Model,
    candidates: impl IntoIterator<Item = i64>,
) -> Result<Vec<i64>> {
    let earlier: Vec<i64> = candidates
        .into_iter()
        .filter(|candidate| *candidate < pipeline.id)
        .collect();
    let Some(key) = pipeline
        .concurrency_key
        .as_deref()
        .filter(|_| !earlier.is_empty())
    else {
        return Ok(Vec::new());
    };
    pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::Id.is_in(earlier))
        .filter(pipeline::Column::RepoId.eq(pipeline.repo_id))
        .filter(pipeline::Column::ConcurrencyKey.eq(key))
        .filter(pipeline::Column::Status.is_not_in(ACTIVE_WORK_STATUSES))
        .order_by_asc(pipeline::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the finished pipelines of a concurrency group")
}

/// Make room in the queue of `group` for one more pipeline: cancel the ones
/// that wait, and leave the one that holds the group alone. Answers the ids of
/// the cancelled.
///
/// The caller holds the group's lock and adds its pipeline in the same
/// transaction.
pub async fn take_place_in_queue(
    db: &impl ConnectionTrait,
    repo_id: i64,
    group: &str,
) -> Result<Vec<i64>> {
    let mut active = pipeline_ops::find_active_pipelines_by_group(db, repo_id, group)
        .await?
        .into_iter();
    // The holder may finish at this very moment, and the next one start. Its
    // row is locked, so that what is cancelled below cannot have begun: until
    // this transaction ends, the holder has not finished for anybody.
    for candidate in active.by_ref() {
        let holds = pipeline::Entity::find_by_id(candidate.id)
            .lock_exclusive()
            .one(db)
            .await
            .context("db: lock the pipeline that holds a concurrency group")?
            .is_some_and(|row| pipeline_ops::is_active_pipeline_work(&row.status));
        if holds {
            break;
        }
    }
    let reason = format!(
        "Canceled before it started: a newer pipeline of the concurrency group '{group}' took \
         its place in the queue."
    );
    let mut replaced = Vec::new();
    for waiting in active {
        if pipeline_ops::cancel_waiting_pipeline_in_transaction(db, waiting.id, &reason)
            .await
            .with_context(|| format!("db: cancel waiting pipeline {}", waiting.id))?
        {
            replaced.push(waiting.id);
        }
    }
    Ok(replaced)
}
