//! Actions jobs held until the jobs they need have finished.
//!
//! A job that lists `needs:` cannot be decided when its pipeline is written:
//! its `if:` may read `needs.<id>.outputs.*` / `needs.<id>.result`, and a job
//! whose needed job was skipped is skipped too, as on GitHub. Such a job is
//! written `pending` with `deferred_condition` set, which keeps it from every
//! runner (see `pipeline_ops::pending_jobs_query` and the claim itself). Once
//! its stage is reached, the CI engine either releases it through
//! [`release_deferred_job`] — it becomes an ordinary pending job — or skips it
//! through [`settle_held_job`].

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::ExprTrait;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};

use crate::entities::{pipeline, pipeline_job, pipeline_stage};
use crate::ops::pipeline_concurrency_ops::{self, EndedPipeline, JobJoining, Joined};
use crate::ops::pipeline_ops;

/// Hold a job until its stage is reached: `decision` is what decides then
/// whether it runs. Written with the graph.
pub async fn set_deferred_condition(
    db: &impl ConnectionTrait,
    job_id: i64,
    decision: &str,
) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(
            pipeline_job::Column::DeferredCondition,
            Expr::value(decision),
        )
        .exec(db)
        .await
        .context("db: write deferred condition")?;
    Ok(())
}

/// The held jobs of one repository whose stage may run now: every stage before
/// theirs succeeded (or finished, for a job that runs after a failure), and
/// their pipeline and stage would let a job of theirs be handed out.
pub async fn ready_deferred_conditions(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    let mut held = pipeline_ops::active_pending_jobs_query(repo_id)
        .filter(pipeline_job::Column::DeferredCondition.is_not_null())
        .all(db)
        .await
        .context("db: find held jobs")?;
    held.sort_by_key(pipeline_job::Model::place);
    Ok(held)
}

/// The repositories with a job the server has yet to decide or expand
/// ([`ready_deferred_conditions`], `pipeline_matrix_ops::ready_deferred_jobs`),
/// whether its stage is reached or not.
pub async fn repositories_with_deferred_jobs(db: &DatabaseConnection) -> Result<Vec<i64>> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::RepoId)
        .distinct()
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::RunnerId.is_null())
        .filter(pipeline_job::Column::RepoId.is_not_null())
        .filter(
            pipeline_job::Column::DeferredCondition
                .is_not_null()
                .or(pipeline_job::Column::DeferredMatrix.is_not_null()),
        )
        .order_by_asc(pipeline_job::Column::RepoId)
        .into_tuple()
        .all(db)
        .await
        .context("db: find repositories with deferred jobs")
}

/// The held jobs of one stage, for a runner that walks the stage itself.
pub async fn deferred_conditions_in_stage(
    db: &impl ConnectionTrait,
    stage_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    let mut held = pipeline_job::Entity::find()
        .filter(pipeline_job::Column::StageId.eq(stage_id))
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::DeferredCondition.is_not_null())
        .all(db)
        .await
        .context("db: find the stage's held jobs")?;
    held.sort_by_key(pipeline_job::Model::place);
    Ok(held)
}

/// What came of [`release_deferred_job`].
#[derive(Debug)]
pub enum Release {
    /// The job is released, and these pipelines ended because it joined its
    /// concurrency group.
    Released(Vec<EndedPipeline>),
    /// Another caller had decided the job.
    Gone,
    /// This pipeline is in the job's concurrency group for a newer commit. The job is
    /// held still, and nothing is written.
    Late(i64),
    /// Somebody is in the group whom [`JobJoining::seen`] does not know. The job is
    /// held still, and nothing is written.
    Unseen,
    /// The job would wait for its concurrency group for ever, for this reason. It
    /// is held still, and nothing is written.
    Never(String),
}

/// Let a held job run: clear its hold, and in the same graph transaction let
/// `on_release` write what only a job that runs gets — its environment, which
/// may put it behind an approval. With `joining` it takes its place in the queue
/// of that concurrency group by the same transaction, and runs once its turn
/// there has come.
///
/// The hold is taken first — cleared only while the job is still a `pending`
/// held job — so of two pollers that reach it together exactly one releases
/// it; [`Release::Gone`] tells the other. A job that waits for an approval and is
/// the last its stage waits for parks the stage and the pipeline at that gate: no
/// other job is left whose end would, and only a parked pipeline is approved.
/// `on_release` takes the transaction by value and hands it back with its
/// verdict; an `Err` from it keeps the hold.
pub async fn release_deferred_job<F, Fut>(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    joining: Option<JobJoining<'_>>,
    on_release: F,
) -> Result<Release>
where
    F: Fn(DatabaseTransaction) -> Fut,
    Fut: std::future::Future<Output = (DatabaseTransaction, Result<()>)>,
{
    let stage = pipeline_ops::get_stage_by_id(db, job.stage_id)
        .await?
        .with_context(|| format!("stage {} of a held job is gone", job.stage_id))?;
    crate::contention::retry_transaction("release a held job", || async {
        let tx = pipeline_concurrency_ops::begin_joining(db)
            .await
            .context("db: begin held job release")?;
        let (tx, outcome) = match take_hold(&tx, job, &stage, joining).await {
            Ok(Release::Released(ended)) => {
                let (tx, written) = on_release(tx).await;
                let parked = match written {
                    Ok(()) => pipeline_ops::try_pause_stage_at_manual(&tx, stage.id).await,
                    Err(error) => Err(error),
                };
                (tx, parked.map(|_| Release::Released(ended)))
            }
            other => (tx, other),
        };
        if matches!(outcome, Ok(Release::Released(_))) {
            tx.commit().await.context("db: commit held job release")?;
        } else if let Err(rollback) = tx.rollback().await {
            tracing::error!(
                job_id = job.id,
                error = %format!("{rollback:#}"),
                "held job release could not be rolled back"
            );
        }
        outcome
    })
    .await
}

/// Clear the hold of `job`, and put the job into the queue of its concurrency
/// group. Only [`Release::Released`] is to be committed.
async fn take_hold(
    tx: &DatabaseTransaction,
    job: &pipeline_job::Model,
    stage: &pipeline_stage::Model,
    joining: Option<JobJoining<'_>>,
) -> Result<Release> {
    let queue = match joining {
        Some(joining) => {
            let repo_id = job
                .repo_id
                .with_context(|| format!("held job {} is of no repository", job.id))?;
            let queue = pipeline_concurrency_ops::lock_to_join(
                tx,
                repo_id,
                stage.pipeline_id,
                joining.joining.group,
            );
            Some((queue.await?, joining))
        }
        None => None,
    };
    pipeline_ops::lock_graph_for_stage_transition(
        tx,
        stage.id,
        stage.pipeline_id,
        "held job release",
    )
    .await?;
    let taken = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job.id))
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::DeferredCondition.is_not_null())
        .col_expr(
            pipeline_job::Column::DeferredCondition,
            Expr::value(Option::<String>::None),
        )
        .exec(tx)
        .await
        .context("db: release the held job")?
        .rows_affected
        == 1;
    if !taken {
        return Ok(Release::Gone);
    }
    let Some((queue, joining)) = queue else {
        return Ok(Release::Released(Vec::new()));
    };
    Ok(
        match pipeline_concurrency_ops::join(tx, queue, job, joining).await? {
            Joined::In(ended) => Release::Released(ended),
            Joined::Late(newer) => Release::Late(newer),
            Joined::Unseen => Release::Unseen,
            Joined::Never(reason) => Release::Never(reason),
        },
    )
}

/// Finish a held job that is not to run, as `outcome`, with `log` saying why,
/// and roll its stage and pipeline up: `skipped` for a held job whose `if:` is
/// false or one of whose needed jobs was skipped, or a matrix placeholder whose
/// needed job was; `failed` for a condition that has no answer; `canceled` for one
/// that came late to its concurrency group. Both holds are cleared: a finished row is never expanded or decided again. A failed one is
/// no longer allowed to fail: `continue-on-error` is about what a job runs, and
/// this one never ran. It cancels the other variants of its matrix like one that
/// ran and failed.
/// `Some(pipeline)` when that finished the pipeline, for the caller's
/// completion hooks.
pub async fn settle_held_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    outcome: &str,
    log: &str,
) -> Result<Option<pipeline::Model>> {
    anyhow::ensure!(
        matches!(outcome, "skipped" | "failed" | "canceled"),
        "a held job finishes skipped, failed or canceled, not {outcome}"
    );
    let stage = pipeline_ops::get_stage_by_id(db, job.stage_id)
        .await?
        .with_context(|| format!("stage {} of a held job is gone", job.stage_id))?;
    crate::contention::retry_transaction("settle a held job", || async {
        let tx = db.begin().await.context("db: begin held job settle")?;
        let step = async {
            pipeline_ops::lock_graph_for_stage_transition(
                &tx,
                stage.id,
                stage.pipeline_id,
                "held job settle",
            )
            .await?;
            let held = pipeline_ops::get_job(&tx, job.id).await?.is_some_and(|row| {
                row.status == "pending"
                    && (row.deferred_condition.is_some() || row.deferred_matrix.is_some())
            });
            let now = chrono::Utc::now().naive_utc();
            if !held
                || !pipeline_ops::settle_job_if_active(
                    &tx,
                    job.id,
                    outcome,
                    None,
                    Some(log),
                    Some(now),
                )
                .await?
            {
                return Ok(None);
            }
            let mut ended = job.clone();
            ended.allow_failure &= outcome != "failed";
            pipeline_job::Entity::update_many()
                .filter(pipeline_job::Column::Id.eq(job.id))
                .col_expr(pipeline_job::Column::AllowFailure, Expr::value(ended.allow_failure))
                .col_expr(
                    pipeline_job::Column::DeferredCondition,
                    Expr::value(Option::<String>::None),
                )
                .col_expr(
                    pipeline_job::Column::DeferredMatrix,
                    Expr::value(Option::<String>::None),
                )
                .exec(&tx)
                .await
                .context("db: clear the finished job's hold")?;
            super::pipeline_matrix_ops::cancel_fail_fast_siblings(&tx, &ended, outcome).await?;
            super::pipeline_matrix_ops::roll_up(&tx, &stage).await
        }
        .await;
        match step {
            Ok(finished) => {
                tx.commit().await.context("db: commit held job settle")?;
                Ok(finished)
            }
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(error = %format!("{rollback:#}"), "held job settle could not be rolled back");
                }
                Err(error)
            }
        }
    })
    .await
}
