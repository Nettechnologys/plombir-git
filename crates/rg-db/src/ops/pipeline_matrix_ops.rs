//! The variants of an Actions matrix job, beside each other.
//!
//! Every variant row carries the matrix job it belongs to (`matrix_group`) and
//! that job's `strategy`, so the two rules that span variants are read off the
//! rows themselves: `fail-fast` cancels the unfinished variants when one fails
//! (inside the failing job's own graph transaction, so the stage rolls up with
//! them), and `max-parallel` caps how many are handed to runners at once.
//!
//! A matrix that reads a needed job's outputs is one placeholder row
//! (`deferred_matrix`) until the stage it is in is reached. It is never handed
//! to a runner: the CI engine replaces it with its variants through
//! [`expand_deferred_job`], or fails it through [`fail_deferred_job`] when what
//! the needed job left does not make a matrix.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};

use crate::entities::pipeline_stage;
use crate::entities::{pipeline, pipeline_job};
use crate::exact;
use crate::ops::{pipeline_concurrency_ops, pipeline_ops};

/// Mark a job as a variant of the matrix job `group`, with that job's
/// strategy. Written with the graph.
pub async fn set_matrix_membership(
    db: &impl ConnectionTrait,
    job_id: i64,
    group: &str,
    fail_fast: bool,
    max_parallel: Option<u32>,
) -> Result<()> {
    let max_parallel = max_parallel
        .map(i32::try_from)
        .transpose()
        .context("max-parallel does not fit the column")?;
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::MatrixGroup, Expr::value(group))
        .col_expr(pipeline_job::Column::MatrixFailFast, Expr::value(fail_fast))
        .col_expr(
            pipeline_job::Column::MatrixMaxParallel,
            Expr::value(max_parallel),
        )
        .exec(db)
        .await
        .context("db: write matrix membership")?;
    Ok(())
}

/// Make a job the placeholder of a matrix decided at run time: `spec` is what
/// its variants will be built from.
pub async fn set_deferred_matrix(db: &impl ConnectionTrait, job_id: i64, spec: &str) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::DeferredMatrix, Expr::value(spec))
        .exec(db)
        .await
        .context("db: write deferred matrix")?;
    Ok(())
}

/// Put a job where the placeholder it is made of stood.
pub async fn put_in_place_of(
    db: &impl ConnectionTrait,
    job_id: i64,
    placeholder: i64,
) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::InPlaceOf, Expr::value(placeholder))
        .exec(db)
        .await
        .context("db: write the place of a matrix variant")?;
    Ok(())
}

/// The placeholders of one repository whose stage may run now: every stage
/// before theirs succeeded, and their pipeline and stage would let a job of
/// theirs be handed out.
pub async fn ready_deferred_jobs(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    pipeline_ops::active_pending_jobs_query(repo_id)
        .filter(pipeline_job::Column::DeferredMatrix.is_not_null())
        .all(db)
        .await
        .context("db: find deferred matrix jobs")
}

/// The placeholders of one stage, for a runner that walks the stage itself.
pub async fn deferred_jobs_in_stage(
    db: &impl ConnectionTrait,
    stage_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    pipeline_job::Entity::find()
        .filter(pipeline_job::Column::StageId.eq(stage_id))
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::DeferredMatrix.is_not_null())
        .order_by_asc(pipeline_job::Column::Id)
        .all(db)
        .await
        .context("db: find the stage's deferred matrix jobs")
}

/// What [`expand_deferred_job`] did.
#[derive(Debug, Default)]
pub struct Expansion {
    /// Whether this caller took the placeholder; `false` when another had.
    pub taken: bool,
    /// The pipeline, when the expansion finished it.
    pub finished: Option<pipeline::Model>,
}

/// Replace a placeholder with its variants, in one graph transaction.
///
/// The placeholder is taken first — deleted only while it is still a
/// `pending` placeholder — so of two pollers that reach it together exactly
/// one writes the variants; [`Expansion::taken`] tells the other. A variant may
/// be written already skipped, and when nothing else of the stage is left no
/// job's end would end it: the stage and the pipeline roll up here.
/// `write_variants` takes the transaction by value and hands it back with its
/// verdict, the shape `run_embedded_graph_transaction` explains; an `Err` from
/// it rolls the placeholder back.
pub async fn expand_deferred_job<F, Fut>(
    db: &DatabaseConnection,
    placeholder: &pipeline_job::Model,
    write_variants: F,
) -> Result<Expansion>
where
    F: Fn(DatabaseTransaction) -> Fut,
    Fut: std::future::Future<Output = (DatabaseTransaction, Result<()>)>,
{
    let stage = pipeline_ops::get_stage_by_id(db, placeholder.stage_id)
        .await?
        .with_context(|| {
            format!(
                "stage {} of a deferred matrix job is gone",
                placeholder.stage_id
            )
        })?;
    crate::contention::retry_transaction("expand a deferred matrix job", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin deferred matrix expansion")?;
        let taken = async {
            pipeline_ops::lock_graph_for_stage_transition(
                &tx,
                stage.id,
                stage.pipeline_id,
                "deferred matrix expansion",
            )
            .await?;
            Ok::<_, anyhow::Error>(
                pipeline_job::Entity::delete_many()
                    .filter(pipeline_job::Column::Id.eq(placeholder.id))
                    .filter(pipeline_job::Column::Status.eq("pending"))
                    .filter(pipeline_job::Column::DeferredMatrix.is_not_null())
                    .exec(&tx)
                    .await
                    .context("db: take the deferred matrix placeholder")?
                    .rows_affected
                    == 1,
            )
        }
        .await;
        let (tx, outcome) = match taken {
            Ok(true) => {
                let (tx, written) = write_variants(tx).await;
                let finished = match written {
                    Ok(()) => roll_up(&tx, &stage).await,
                    Err(error) => Err(error),
                };
                let expansion = finished.map(|finished| Expansion {
                    taken: true,
                    finished,
                });
                (tx, expansion)
            }
            Ok(false) => (tx, Ok(Expansion::default())),
            Err(error) => (tx, Err(error)),
        };
        match outcome {
            Ok(expansion) => {
                tx.commit()
                    .await
                    .context("db: commit deferred matrix expansion")?;
                Ok(expansion)
            }
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(
                        job_id = placeholder.id,
                        error = %format!("{rollback:#}"),
                        "deferred matrix expansion failed and could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// End `stage` when nothing of it is left to run, and its pipeline with the
/// last stage: `Some(pipeline)` when that finished it. In the transaction that
/// wrote a job's end, with the graph locked.
pub(crate) async fn roll_up(
    tx: &DatabaseTransaction,
    stage: &pipeline_stage::Model,
) -> Result<Option<pipeline::Model>> {
    if pipeline_ops::try_update_stage(tx, stage.id)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    if pipeline_ops::try_update_pipeline(tx, stage.pipeline_id)
        .await?
        .is_none()
    {
        pipeline_ops::pause_at_reached_gate(tx, stage.pipeline_id).await?;
        return Ok(None);
    }
    pipeline_ops::get_pipeline(tx, stage.pipeline_id).await
}

/// Fail a placeholder whose matrix has no expansion — what the needed job
/// left is not a matrix, or one past the cap — with `log` saying why, and roll
/// its stage and pipeline up, `continue-on-error` or not: no variant ran, and
/// `fail-fast` has none to cancel, for the placeholder is there instead of them.
/// `Some(pipeline)` when that finished the pipeline, for the caller's completion
/// hooks.
pub async fn fail_deferred_job(
    db: &DatabaseConnection,
    placeholder: &pipeline_job::Model,
    log: &str,
) -> Result<Option<pipeline::Model>> {
    let stage = pipeline_ops::get_stage_by_id(db, placeholder.stage_id)
        .await?
        .with_context(|| {
            format!(
                "stage {} of a deferred matrix job is gone",
                placeholder.stage_id
            )
        })?;
    crate::contention::retry_transaction("fail a deferred matrix job", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin deferred matrix failure")?;
        let step = async {
            pipeline_ops::lock_graph_for_stage_transition(
                &tx,
                stage.id,
                stage.pipeline_id,
                "deferred matrix failure",
            )
            .await?;
            let now = chrono::Utc::now().naive_utc();
            if !pipeline_ops::settle_job_if_active(
                &tx,
                placeholder.id,
                "failed",
                None,
                Some(log),
                Some(now),
            )
            .await?
            {
                return Ok(None);
            }
            pipeline_job::Entity::update_many()
                .filter(pipeline_job::Column::Id.eq(placeholder.id))
                .col_expr(pipeline_job::Column::AllowFailure, Expr::value(false))
                .col_expr(
                    pipeline_job::Column::DeferredMatrix,
                    Expr::value(Option::<String>::None),
                )
                .exec(&tx)
                .await
                .context("db: clear the failed deferred matrix")?;
            roll_up(&tx, &stage).await
        }
        .await;
        match step {
            Ok(status) => {
                tx.commit()
                    .await
                    .context("db: commit deferred matrix failure")?;
                Ok(status)
            }
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(error = %format!("{rollback:#}"), "deferred matrix failure could not be rolled back");
                }
                Err(error)
            }
        }
    })
    .await
}

/// `strategy.fail-fast`: once a variant of a matrix job has failed, cancel
/// every variant of the same job that has not finished. Called in the failing
/// job's own transaction, after its result is written and before its stage
/// rolls up, so the roll-up sees the cancellations.
///
/// A variant that failed under `continue-on-error` does not count, as on
/// GitHub. Returns how many variants were canceled.
pub(crate) async fn cancel_fail_fast_siblings(
    db: &impl ConnectionTrait,
    failed: &pipeline_job::Model,
    status: &str,
) -> Result<u64> {
    if !matches!(status, "failed" | "failure" | "error") || failed.allow_failure {
        return Ok(0);
    }
    let (Some(group), Some(true)) = (failed.matrix_group.as_deref(), failed.matrix_fail_fast)
    else {
        return Ok(0);
    };
    let siblings = pipeline_ops::without_log(pipeline_job::Entity::find())
        .filter(pipeline_job::Column::StageId.eq(failed.stage_id))
        .filter(exact::eq(
            db.get_database_backend(),
            pipeline_job::Column::MatrixGroup,
            group,
        ))
        .filter(pipeline_job::Column::Id.ne(failed.id))
        .filter(pipeline_job::Column::Status.is_in(pipeline_ops::ACTIVE_WORK_STATUSES))
        // They are written in the order every transition locks jobs in.
        .order_by_asc(pipeline_job::Column::Id)
        .all(db)
        .await
        .context("db: find the unfinished variants of a failed matrix job")?;
    let now = chrono::Utc::now().naive_utc();
    let reason = format!(
        "Canceled: `{}` failed, and the matrix job's strategy.fail-fast is on.\n",
        failed.name
    );
    let to_stop: Vec<(i64, Option<i64>)> = siblings
        .iter()
        .filter(|job| pipeline_concurrency_ops::is_at_work(&job.status))
        .map(|job| (job.id, job.runner_id))
        .collect();
    if !to_stop.is_empty() {
        let stage = pipeline_ops::get_stage_by_id(db, failed.stage_id).await?;
        let pipeline_id = stage
            .context("db: the stage of a failed job is gone")?
            .pipeline_id;
        let pipeline = pipeline_ops::get_pipeline(db, pipeline_id)
            .await?
            .context("db: the pipeline of a failed job is gone")?;
        pipeline_concurrency_ops::await_stop(db, &pipeline, &to_stop).await?;
    }
    for sibling in &siblings {
        pipeline_ops::update_job_result(db, sibling.id, "canceled", None, None, None, Some(now))
            .await?;
        pipeline_ops::log_reason_of_end(db, sibling, &reason).await?;
    }
    Ok(siblings.len() as u64)
}

/// `strategy.max-parallel`: whether one more variant of the matrix `group` of
/// stage `stage_id`, which allows `limit` at once, may be handed to a runner now.
pub(crate) async fn below_max_parallel(
    db: &impl ConnectionTrait,
    stage_id: i64,
    group: Option<&str>,
    limit: i32,
) -> Result<bool> {
    let Some(group) = group else {
        return Ok(true);
    };
    let in_flight = pipeline_job::Entity::find()
        .filter(pipeline_job::Column::StageId.eq(stage_id))
        .filter(exact::eq(
            db.get_database_backend(),
            pipeline_job::Column::MatrixGroup,
            group,
        ))
        .filter(pipeline_job::Column::Status.is_in(["assigned", "running"]))
        .count(db)
        .await
        .context("db: count the matrix variants in flight")?;
    Ok(in_flight < u64::try_from(limit.max(1)).unwrap_or(1))
}
