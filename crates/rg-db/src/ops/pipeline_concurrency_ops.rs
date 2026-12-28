//! The queue of a `concurrency.group` (card_e7e839ab9027).
//!
//! A group runs one pipeline at a time. The one with the lowest id among its
//! active pipelines holds the group; any other waits until every pipeline
//! before it has finished. Nothing records that: it follows from the rows, so
//! there is no wake-up to lose and nothing to repair after a restart. It holds
//! because a finished pipeline never becomes active again — a retry is a new
//! one — and because ids are given out under the group's lock
//! ([`acquire_pipeline_concurrency_lock`](super::pipeline_ops::acquire_pipeline_concurrency_lock)):
//! a pipeline whose turn has come keeps it. A job left to stop is written down
//! before its own pipeline has finished, so it takes no turn away either.
//!
//! A pipeline that has finished may have work left that has not stopped. For a
//! job of a registered runner the rows say so ([`await_stop`]): the group stays
//! busy until the runner reports the end of the job, or [`STOP_PATIENCE`] has
//! passed. For the embedded runner they do not: a canceled pipeline of its may
//! have left a container or a process at work, and it looks for those itself
//! before it begins ([`finished_ahead_of`]).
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
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};

use crate::entities::{pipeline, runner_job_stop};
use crate::ops::pipeline_ops::{self, ACTIVE_WORK_STATUSES};

/// How long a group waits for a registered runner to report that it has stopped
/// a job the server ended.
///
/// A runner asks about its job every fifteen seconds and kills what it runs, so
/// a report that has not come by now is not coming: the runner was killed, or it
/// is of a version that does not ask.
const STOP_PATIENCE: chrono::Duration = chrono::Duration::minutes(5);

/// Whether a registered runner may be at work on a job with this status and this
/// `runner_id`. On one that was handed out and not started it is not, and once
/// the job has ended its start is refused.
pub(crate) fn is_at_work(status: &str, runner_id: Option<i64>) -> bool {
    status == "running" && runner_id.is_some()
}

/// Keep the group of `pipeline` busy with `jobs`, which the caller ends in this
/// transaction and a registered runner [is at work](is_at_work) on.
pub(crate) async fn await_stop(
    db: &impl ConnectionTrait,
    pipeline: &pipeline::Model,
    jobs: &[i64],
) -> Result<()> {
    let Some(key) = pipeline.concurrency_key.as_deref() else {
        return Ok(());
    };
    if jobs.is_empty() {
        return Ok(());
    }
    let held_until = chrono::Utc::now() + STOP_PATIENCE;
    let stops = jobs.iter().map(|job_id| runner_job_stop::ActiveModel {
        job_id: Set(*job_id),
        pipeline_id: Set(pipeline.id),
        repo_id: Set(pipeline.repo_id),
        concurrency_key: Set(key.to_string()),
        held_until: Set(held_until),
    });
    runner_job_stop::Entity::insert_many(stops)
        .exec_without_returning(db)
        .await
        .context("db: keep a concurrency group busy with the jobs to stop")?;
    Ok(())
}

/// The runner of `job_id` has reported its end, so nothing of it is at work.
pub(crate) async fn has_stopped(db: &impl ConnectionTrait, job_id: i64) -> Result<()> {
    runner_job_stop::Entity::delete_by_id(job_id)
        .exec(db)
        .await
        .context("db: free a concurrency group of a job that has stopped")?;
    Ok(())
}

/// Remove the holds that are over. They keep no group busy any more: their runner
/// never reported.
pub async fn forget_overdue_stops(db: &impl ConnectionTrait) -> Result<()> {
    runner_job_stop::Entity::delete_many()
        .filter(runner_job_stop::Column::HeldUntil.lte(chrono::Utc::now()))
        .exec(db)
        .await
        .context("db: remove the holds of concurrency groups that are over")?;
    Ok(())
}

/// The condition, on a row of `pipelines`, that no earlier pipeline of its
/// group is active or has a job left to stop. A pipeline without a group always
/// meets it.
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
    let stop = |column| Expr::col((runner_job_stop::Entity, column));
    let mut stopping = Query::select();
    stopping
        .column((runner_job_stop::Entity, runner_job_stop::Column::JobId))
        .from(runner_job_stop::Entity)
        .and_where(
            stop(runner_job_stop::Column::RepoId)
                .equals((pipeline::Entity, pipeline::Column::RepoId)),
        )
        .and_where(
            stop(runner_job_stop::Column::ConcurrencyKey)
                .equals((pipeline::Entity, pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            stop(runner_job_stop::Column::PipelineId)
                .lt(Expr::col((pipeline::Entity, pipeline::Column::Id))),
        )
        .and_where(stop(runner_job_stop::Column::HeldUntil).gt(chrono::Utc::now()));
    Expr::exists(ahead).not().and(Expr::exists(stopping).not())
}

/// For each of `pipelines` that waits for its group, the pipeline that holds
/// the group: an active one, or one with a job left to stop.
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
    let mut holders: Vec<(i64, i64, Option<String>)> = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .column(pipeline::Column::RepoId)
        .column(pipeline::Column::ConcurrencyKey)
        .filter(pipeline::Column::RepoId.is_in(repos.iter().copied()))
        .filter(pipeline::Column::ConcurrencyKey.is_in(keys.iter().copied()))
        .filter(pipeline::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .into_tuple()
        .all(db)
        .await
        .context("db: find the pipelines that hold a concurrency group")?;
    let stopping: Vec<runner_job_stop::Model> = runner_job_stop::Entity::find()
        .filter(runner_job_stop::Column::RepoId.is_in(repos))
        .filter(runner_job_stop::Column::ConcurrencyKey.is_in(keys))
        .filter(runner_job_stop::Column::HeldUntil.gt(chrono::Utc::now()))
        .all(db)
        .await
        .context("db: find the jobs left to stop in a concurrency group")?;
    holders.extend(
        stopping
            .into_iter()
            .map(|stop| (stop.pipeline_id, stop.repo_id, Some(stop.concurrency_key))),
    );
    Ok(waiting
        .into_iter()
        .filter_map(|(row, key)| {
            holders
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
/// For the rows they hold nothing up any more. Whether something the embedded
/// runner started for them is still at work is not in the database.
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

/// Cancel `pipeline_id`, which the caller has added to `group` in this transaction, for
/// `reason`: it came late and is not to run.
pub async fn give_way(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    group: &str,
    reason: &str,
) -> Result<()> {
    let reason = format!(
        "Canceled before it started: it came late to the concurrency group '{group}'; {reason}."
    );
    pipeline_ops::cancel_waiting_pipeline_in_transaction(db, pipeline_id, &reason)
        .await
        .with_context(|| format!("db: cancel late pipeline {pipeline_id}"))?;
    Ok(())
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
