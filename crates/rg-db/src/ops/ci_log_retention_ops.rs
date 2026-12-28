//! Deleting the logs of CI jobs that are older than their repository keeps them
//! (card_d2d1294d9d26).
//!
//! The log of a job is in three places: `pipeline_jobs.log`, `job_log_chunks` and
//! `pipeline_job_steps.log`. [`remove_log`] empties all of them and writes when it
//! did into [`pipeline_job::Model::log_removed_at`]; the job itself stays. Only a
//! job that has finished is touched, and every statement asks for that again: what
//! was read about a job before says nothing about what it is doing now.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use sea_orm::sea_query::{Expr, Query, SelectStatement, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DatabaseTransaction, EntityTrait, FromQueryResult,
    QueryFilter, QueryOrder, QuerySelect, Select, TransactionTrait,
};

use super::pipeline_ops::{ACTIVE_WORK_STATUSES, LIVE_LOG_IS_OVER};
use crate::entities::{
    ci_retention_policy, job_log_chunk, pipeline, pipeline_job, pipeline_job_step, pipeline_stage,
};

/// How many pieces of a log go in one transaction. One is up to 32 KiB.
const PIECES_AT_ONCE: usize = 200;
/// How many jobs [`name_repositories`] writes to at once.
const JOBS_AT_ONCE: u64 = 500;

/// How long the repositories keep logs that have chosen it themselves, by id.
pub async fn chosen_days(db: &DatabaseConnection) -> Result<HashMap<i64, i32>> {
    let chosen: Vec<(i64, i32)> = ci_retention_policy::Entity::find()
        .select_only()
        .column(ci_retention_policy::Column::RepoId)
        .column(ci_retention_policy::Column::LogRetentionDays)
        .filter(ci_retention_policy::Column::LogRetentionDays.is_not_null())
        .into_tuple()
        .all(db)
        .await
        .context("db: list the repositories with a log retention of their own")?;
    Ok(chosen.into_iter().collect())
}

/// The first repository after `repo_id` that has jobs. One probe of an index,
/// however many jobs there are.
pub async fn next_repository(db: &DatabaseConnection, repo_id: i64) -> Result<Option<i64>> {
    pipeline_job::Entity::find()
        .select_only()
        .column_as(pipeline_job::Column::RepoId.min(), "repo_id")
        .filter(pipeline_job::Column::RepoId.gt(repo_id))
        .into_tuple::<Option<i64>>()
        .one(db)
        .await
        .context("db: find the next repository with jobs")
        .map(Option::flatten)
}

/// Write down the repository of the jobs that do not name theirs: those that had
/// finished before `m20261226_000015_queue_of_a_repository`. Only the jobs of
/// `repo_id`, if there is one. Once there are none left this is one probe of an
/// index. It ends early, between two portions, once `stopped` says so.
pub async fn name_repositories(
    db: &DatabaseConnection,
    repo_id: Option<i64>,
    stopped: impl Fn() -> bool,
) -> Result<()> {
    let mut nameless = Condition::all().add(pipeline_job::Column::RepoId.is_null());
    if let Some(repo_id) = repo_id {
        nameless = nameless.add(pipeline_job::Column::StageId.in_subquery(stages_of(repo_id)));
    }
    let mut before = Vec::new();
    loop {
        let jobs: Vec<i64> = pipeline_job::Entity::find()
            .select_only()
            .column(pipeline_job::Column::Id)
            .filter(nameless.clone())
            .limit(JOBS_AT_ONCE)
            .into_tuple()
            .all(db)
            .await
            .context("db: list the jobs that name no repository")?;
        if jobs.is_empty() || stopped() {
            return Ok(());
        }
        anyhow::ensure!(
            jobs != before,
            "db: {} jobs belong to no repository",
            jobs.len()
        );
        let these = &jobs;
        crate::contention::retry_transaction("name the repository of jobs", || async move {
            pipeline_job::Entity::update_many()
                .col_expr(pipeline_job::Column::RepoId, repository_of_the_job())
                .filter(pipeline_job::Column::Id.is_in(these.iter().copied()))
                .exec(db)
                .await
                .context("db: name the repository of jobs")
        })
        .await?;
        before = jobs;
    }
}

fn stages_of(repo_id: i64) -> SelectStatement {
    Query::select()
        .column((pipeline_stage::Entity, pipeline_stage::Column::Id))
        .from(pipeline_stage::Entity)
        .inner_join(
            pipeline::Entity,
            Expr::col((pipeline::Entity, pipeline::Column::Id))
                .equals((pipeline_stage::Entity, pipeline_stage::Column::PipelineId)),
        )
        .and_where(Expr::col((pipeline::Entity, pipeline::Column::RepoId)).eq(repo_id))
        .to_owned()
}

fn repository_of_the_job() -> SimpleExpr {
    let repository = Query::select()
        .column((pipeline::Entity, pipeline::Column::RepoId))
        .from(pipeline::Entity)
        .inner_join(
            pipeline_stage::Entity,
            Expr::col((pipeline_stage::Entity, pipeline_stage::Column::PipelineId))
                .equals((pipeline::Entity, pipeline::Column::Id)),
        )
        .and_where(
            Expr::col((pipeline_stage::Entity, pipeline_stage::Column::Id))
                .equals((pipeline_job::Entity, pipeline_job::Column::StageId)),
        )
        .to_owned();
    SimpleExpr::SubQuery(None, Box::new(repository.into_sub_query_statement()))
}

/// A finished job whose log is old enough to go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromQueryResult)]
pub struct DueLog {
    pub id: i64,
    pub finished_at: NaiveDateTime,
}

/// The finished jobs, and no others.
fn finished_before(before: NaiveDateTime) -> Condition {
    Condition::all()
        .add(pipeline_job::Column::FinishedAt.lt(before))
        .add(pipeline_job::Column::Status.is_not_in(ACTIVE_WORK_STATUSES))
}

/// Up to `limit` jobs of `repo_id` that finished before `before` and have a log,
/// the oldest first, after `after`.
pub async fn due_logs(
    db: &DatabaseConnection,
    repo_id: i64,
    before: NaiveDateTime,
    after: Option<DueLog>,
    limit: u64,
) -> Result<Vec<DueLog>> {
    due_logs_query(repo_id, before, after, limit)
        .into_model::<DueLog>()
        .all(db)
        .await
        .context("db: list the logs that are kept no longer")
}

pub(crate) fn due_logs_query(
    repo_id: i64,
    before: NaiveDateTime,
    after: Option<DueLog>,
    limit: u64,
) -> Select<pipeline_job::Entity> {
    let mut due = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .column(pipeline_job::Column::FinishedAt)
        .filter(pipeline_job::Column::RepoId.eq(repo_id))
        .filter(pipeline_job::Column::LogRemovedAt.is_null())
        .filter(finished_before(before))
        .filter(
            Condition::any()
                .add(pipeline_job::Column::LogLength.gt(0))
                .add(pipeline_job::Column::Log.is_not_null())
                .add(Expr::exists(step_with_a_log())),
        );
    if let Some(after) = after {
        // The first is implied by the second, and is what the index is read from.
        due = due
            .filter(pipeline_job::Column::FinishedAt.gte(after.finished_at))
            .filter(
                Condition::any()
                    .add(pipeline_job::Column::FinishedAt.gt(after.finished_at))
                    .add(pipeline_job::Column::Id.gt(after.id)),
            );
    }
    due.order_by_asc(pipeline_job::Column::FinishedAt)
        .order_by_asc(pipeline_job::Column::Id)
        .limit(limit)
}

fn step_with_a_log() -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(pipeline_job_step::Entity)
        .and_where(
            Expr::col((pipeline_job_step::Entity, pipeline_job_step::Column::JobId))
                .equals((pipeline_job::Entity, pipeline_job::Column::Id)),
        )
        .and_where(pipeline_job_step::Column::Log.is_not_null())
        .to_owned()
}

enum Removal {
    /// The job is not finished, or not that long ago, or its log is deleted already.
    NotDue,
    /// The end of the log is gone, and there is more.
    Shorter,
    Done,
}

/// Delete the log of job `id` and of its steps if the job finished before `before`,
/// and say whether it did.
///
/// A long log goes in several transactions, its end first. After each one what is
/// left is a whole log, only shorter, so that one which is cut off there is due
/// again and is finished by the next pass. That is also how it is left once `stopped`
/// says so.
pub async fn remove_log(
    db: &DatabaseConnection,
    id: i64,
    before: NaiveDateTime,
    stopped: impl Fn() -> bool,
) -> Result<bool> {
    loop {
        let removal = crate::contention::retry_transaction("delete an old job log", || async {
            let transaction = db.begin().await.context("db: begin deleting a job log")?;
            let removal = remove_portion(&transaction, id, before).await?;
            transaction
                .commit()
                .await
                .context("db: commit deleting a job log")?;
            Ok(removal)
        })
        .await?;
        match removal {
            Removal::NotDue => return Ok(false),
            Removal::Shorter if stopped() => return Ok(false),
            Removal::Shorter => {}
            Removal::Done => return Ok(true),
        }
    }
}

async fn remove_portion(
    transaction: &DatabaseTransaction,
    id: i64,
    before: NaiveDateTime,
) -> Result<Removal> {
    // Holds the row, as whoever adds to the log does first. A write that changes
    // nothing is no row to MySQL, so this one does; what the length is by the end is
    // written below.
    let held = pipeline_job::Entity::update_many()
        .col_expr(
            pipeline_job::Column::LogLength,
            Expr::col(pipeline_job::Column::LogLength).add(1),
        )
        .filter(pipeline_job::Column::Id.eq(id))
        .filter(pipeline_job::Column::LogRemovedAt.is_null())
        .filter(finished_before(before))
        .exec(transaction)
        .await
        .context("db: hold a job to delete its log")?;
    if held.rows_affected == 0 {
        return Ok(Removal::NotDue);
    }
    let pieces = || job_log_chunk::Column::JobId.eq(id);
    // Where the last pieces start, and one more to see if there are others before.
    let starts: Vec<i64> = job_log_chunk::Entity::find()
        .select_only()
        .column(job_log_chunk::Column::StartOffset)
        .filter(pieces())
        .order_by_desc(job_log_chunk::Column::StartOffset)
        .limit(PIECES_AT_ONCE as u64 + 1)
        .into_tuple()
        .all(transaction)
        .await
        .context("db: find the end of a job log")?;
    let job = pipeline_job::Entity::update_many().filter(pipeline_job::Column::Id.eq(id));
    if starts.len() > PIECES_AT_ONCE {
        let from = starts[PIECES_AT_ONCE - 1];
        job_log_chunk::Entity::delete_many()
            .filter(pieces())
            .filter(job_log_chunk::Column::StartOffset.gte(from))
            .exec(transaction)
            .await
            .context("db: delete the end of a job log")?;
        job.col_expr(pipeline_job::Column::LogLength, Expr::value(from))
            .exec(transaction)
            .await
            .context("db: shorten a job log")?;
        return Ok(Removal::Shorter);
    }
    job_log_chunk::Entity::delete_many()
        .filter(pieces())
        .exec(transaction)
        .await
        .context("db: delete a job log")?;
    pipeline_job_step::Entity::update_many()
        .col_expr(
            pipeline_job_step::Column::Log,
            Expr::value(Option::<String>::None),
        )
        .filter(pipeline_job_step::Column::JobId.eq(id))
        .filter(pipeline_job_step::Column::Log.is_not_null())
        .exec(transaction)
        .await
        .context("db: delete the logs of the steps of a job")?;
    job.col_expr(
        pipeline_job::Column::Log,
        Expr::value(Option::<String>::None),
    )
    .col_expr(pipeline_job::Column::LogLength, Expr::value(0_i64))
    .col_expr(pipeline_job::Column::LogKept, Expr::value(0_i64))
    .col_expr(pipeline_job::Column::LogKeptBytes, Expr::value(0_i64))
    .col_expr(
        pipeline_job::Column::LiveLogNext,
        Expr::value(LIVE_LOG_IS_OVER),
    )
    .col_expr(
        pipeline_job::Column::LogRemovedAt,
        Expr::value(Some(chrono::Utc::now().naive_utc())),
    )
    .exec(transaction)
    .await
    .context("db: write down that a job log is deleted")?;
    Ok(Removal::Done)
}
