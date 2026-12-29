//! Database operations for CI/CD pipelines.

use anyhow::{Context, Result};
use sea_orm::sea_query::{Alias, Expr, Func, OnConflict, Query, SelectStatement, SimpleExpr};
use sea_orm::*;

use crate::concurrency_key::concurrency_key;
use crate::entities::{
    job_log_chunk, pipeline, pipeline_concurrency_lock, pipeline_job, pipeline_job_step,
    pipeline_stage,
};
use crate::exact;
use crate::ops::pipeline_concurrency_ops;
use crate::ops::runner_ops::{
    lock_live_runner, mark_busy_runner_online, mark_starting_runner_busy,
};

// ── Pipeline ops ─────────────────────────────────────────────────

/// Create a new pipeline record.
///
/// Takes any [`ConnectionTrait`] — a pool *or* a transaction — because a
/// pipeline row on its own is not a pipeline: until its stages and jobs are
/// written too, its graph is a subset of what the CI config declared, and the
/// job scheduler cannot tell the two apart. `rg_ci::trigger_pipeline` therefore
/// writes the whole graph through one transaction; see the note there.
pub async fn create_pipeline(
    db: &impl ConnectionTrait,
    repo_id: i64,
    commit_sha: &str,
    ref_name: &str,
    trigger_type: &str,
    triggered_by: Option<i64>,
) -> Result<pipeline::Model> {
    create_pipeline_row(
        db,
        NewPipeline {
            repo_id,
            commit_sha,
            ref_name,
            trigger_type,
            triggered_by,
            concurrency_group: None,
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
}

/// Everything a pipeline row records about the run that produced it.
///
/// A struct rather than nine positional arguments because four of them — the
/// concurrency group, the dispatch inputs, the base branch and the previous
/// revision — are all `Option<&str>` and would sit next to each other:
/// swapping any two compiles, and produces a pipeline serialized on a JSON blob
/// while its inputs are silently a group name, or one filtered on a commit sha
/// while its diff is taken against a branch name.
pub struct NewPipeline<'a> {
    pub repo_id: i64,
    pub commit_sha: &'a str,
    pub ref_name: &'a str,
    pub trigger_type: &'a str,
    pub triggered_by: Option<i64>,
    /// The resolved `concurrency.group` this pipeline joins, compared by its
    /// [`concurrency_key`]. `None` is the honest
    /// answer for a workflow with no `concurrency:` block: it neither waits for
    /// a group nor is cancelled by one.
    pub concurrency_group: Option<&'a str>,
    /// The caller's own `workflow_dispatch` inputs as a JSON object, for the
    /// retry that has to run this pipeline again with the values it was started
    /// with. See [`pipeline::Model::dispatch_inputs`].
    pub dispatch_inputs: Option<&'a str>,
    /// The branch this run's `on:` filters were matched against, for the retry
    /// that has to be filtered the same way. See
    /// [`pipeline::Model::base_branch`].
    pub base_branch: Option<&'a str>,
    /// The branch a `pull_request` run's pull request comes from. See
    /// [`pipeline::Model::head_branch`].
    pub head_branch: Option<&'a str>,
    /// Where the ref stood before the event that produced this run, for the
    /// retry whose `paths:` filters have to see the same diff. See
    /// [`pipeline::Model::previous_sha`].
    pub previous_sha: Option<&'a str>,
    /// The workflow file and `- cron:` entry a `schedule` run fired for. See
    /// [`pipeline::Model::schedule_workflow`].
    pub schedule: Option<(&'a str, &'a str)>,
    /// What the run is shown under, from `run-name:`. See
    /// [`pipeline::Model::run_name`].
    pub run_name: Option<&'a str>,
}

/// Create a pipeline row recording the full provenance of its run.
///
/// [`create_pipeline`] is the plain spelling for a run whose provenance is the
/// event, the ref and the commit alone.
pub async fn create_pipeline_row(
    db: &impl ConnectionTrait,
    new: NewPipeline<'_>,
) -> Result<pipeline::Model> {
    let sender_id = new.triggered_by;
    create_pipeline_row_sent_by(db, new, sender_id).await
}

/// [`create_pipeline_row`] with a sender of its own, see
/// [`pipeline::Model::sender_id`].
pub async fn create_pipeline_row_sent_by(
    db: &impl ConnectionTrait,
    new: NewPipeline<'_>,
    sender_id: Option<i64>,
) -> Result<pipeline::Model> {
    let now = chrono::Utc::now().naive_utc();
    let model = pipeline::ActiveModel {
        repo_id: Set(new.repo_id),
        commit_sha: Set(new.commit_sha.to_string()),
        ref_name: Set(new.ref_name.to_string()),
        status: Set("pending".to_string()),
        trigger_type: Set(new.trigger_type.to_string()),
        triggered_by: Set(new.triggered_by),
        sender_id: Set(sender_id),
        concurrency_group: Set(new.concurrency_group.map(str::to_string)),
        concurrency_key: Set(new.concurrency_group.map(concurrency_key)),
        dispatch_inputs: Set(new.dispatch_inputs.map(str::to_string)),
        base_branch: Set(new.base_branch.map(str::to_string)),
        head_branch: Set(new.head_branch.map(str::to_string)),
        previous_sha: Set(new.previous_sha.map(str::to_string)),
        schedule_workflow: Set(new.schedule.map(|(workflow, _)| workflow.to_string())),
        schedule_cron: Set(new.schedule.map(|(_, cron)| cron.to_string())),
        run_name: Set(new.run_name.map(str::to_string)),
        started_at: Set(None),
        finished_at: Set(None),
        created_at: Set(now),
        ..Default::default()
    };
    let result = model.insert(db).await.context("db: create pipeline")?;
    Ok(result)
}

/// Get a pipeline by ID.
pub async fn get_pipeline(db: &impl ConnectionTrait, id: i64) -> Result<Option<pipeline::Model>> {
    pipeline::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: get pipeline")
}

/// Paginated list of pipelines for a repo. Returns (data, total).
pub async fn list_pipelines_by_repo_paginated(
    db: &DatabaseConnection,
    repo_id: i64,
    offset: u64,
    limit: u64,
) -> Result<(Vec<pipeline::Model>, i64)> {
    let base = pipelines_page_query(repo_id);

    let total = base
        .clone()
        .count(db)
        .await
        .context("db: count pipelines by repo")? as i64;
    let pipelines = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list pipelines by repo (paginated)")?;

    Ok((pipelines, total))
}

/// The ordered selection [`list_pipelines_by_repo_paginated`] cuts a page
/// from, kept apart so `query_plan_tests` explains the statement the server
/// sends.
pub(crate) fn pipelines_page_query(repo_id: i64) -> Select<pipeline::Entity> {
    pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .order_by_desc(pipeline::Column::CreatedAt)
        .order_by_desc(pipeline::Column::Id)
}

/// Every job id owned by `repo_id`, walked repo → pipeline → stage → job.
///
/// Repository deletion needs this because CI artifacts are stored under
/// `artifacts/jobs/<job_id>/…` — a key that carries the job, not the
/// repository, so there is no single storage prefix to hand to the deletion
/// path. Ownership has to be read out of the database instead of guessed from
/// a string prefix.
///
/// One id-only statement, the ownership walk expressed as nested subqueries
/// rather than as id lists carried between three round-trips. The lists used
/// to be bound as `IN (?, ?, …)` parameters, and a repository with a long CI
/// history has more stages and jobs than PostgreSQL's 65 535-parameter ceiling
/// — so deleting exactly the repositories with the most to clean up failed
/// before it started. A subquery binds one value however long the history is,
/// and the per-stage walk [`crate::ops::artifact_ops::list_by_pipeline`] once
/// did is not an option either: one query per stage.
pub async fn list_job_ids_by_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<i64>> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(
            pipeline_job::Column::StageId.in_subquery(
                pipeline_stage::Entity::find()
                    .select_only()
                    .column(pipeline_stage::Column::Id)
                    .filter(
                        pipeline_stage::Column::PipelineId.in_subquery(
                            pipeline::Entity::find()
                                .select_only()
                                .column(pipeline::Column::Id)
                                .filter(pipeline::Column::RepoId.eq(repo_id))
                                .into_query(),
                        ),
                    )
                    .into_query(),
            ),
        )
        .into_tuple()
        .all(db)
        .await
        .context("db: list job ids by repo")
}

/// Update pipeline status.
pub async fn update_pipeline_status(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    started_at: Option<chrono::NaiveDateTime>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<()> {
    let model = pipeline::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: find pipeline for status update")?
        .ok_or_else(|| anyhow::anyhow!("pipeline {} not found", id))?;

    let mut active: pipeline::ActiveModel = model.into();
    active.status = Set(status.to_string());
    if started_at.is_some() {
        active.started_at = Set(started_at);
    }
    if finished_at.is_some() {
        active.finished_at = Set(finished_at);
    }
    active
        .update(db)
        .await
        .context("db: update pipeline status")?;
    Ok(())
}

// ── Stage ops ────────────────────────────────────────────────────

/// Create a pipeline stage.
///
/// Connection-agnostic for the same reason as [`create_pipeline`].
pub async fn create_stage(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    name: &str,
    stage_order: i32,
) -> Result<pipeline_stage::Model> {
    let model = pipeline_stage::ActiveModel {
        pipeline_id: Set(pipeline_id),
        name: Set(name.to_string()),
        stage_order: Set(stage_order),
        status: Set("pending".to_string()),
        started_at: Set(None),
        finished_at: Set(None),
        ..Default::default()
    };
    let result = model.insert(db).await.context("db: create stage")?;
    Ok(result)
}

/// Get stages for a pipeline.
pub async fn list_stages_by_pipeline(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<Vec<pipeline_stage::Model>> {
    pipeline_stage::Entity::find()
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .order_by_asc(pipeline_stage::Column::StageOrder)
        .all(db)
        .await
        .context("db: list stages by pipeline")
}

/// Update stage status.
pub async fn update_stage_status(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    started_at: Option<chrono::NaiveDateTime>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<()> {
    let model = pipeline_stage::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: find stage for status update")?
        .ok_or_else(|| anyhow::anyhow!("stage {} not found", id))?;

    let mut active: pipeline_stage::ActiveModel = model.into();
    active.status = Set(status.to_string());
    if started_at.is_some() {
        active.started_at = Set(started_at);
    }
    if finished_at.is_some() {
        active.finished_at = Set(finished_at);
    }
    active.update(db).await.context("db: update stage status")?;
    Ok(())
}

// ── Job ops ──────────────────────────────────────────────────────

/// What a job that names no `when:` waits for.
///
/// The value is the CI engine's, but the fallback is applied here — a caller
/// that has nothing to say about `when` passes `None`, and this is the row that
/// gets written. `docs/ci.md` states it in the `when` row of its job table, so
/// it is a name rather than a literal: the check that holds that page to this
/// value has to have something to hold it to (`rg-ci/src/config.rs`).
pub const DEFAULT_JOB_WHEN: &str = "on_success";

/// The `when_condition` of a job that is reached even after an earlier stage
/// failed: an Actions job that waits for another one, or whose workflow file
/// stands behind another in the pipeline. Its stage only orders it — it is held
/// until the stages before it have finished, and then runs or is skipped by how
/// the jobs it depends on ended. Every other job of a stage after a failed one
/// is skipped ([`try_update_stage`]): one of a native pipeline, and one written
/// before every Actions job with `needs:` carried this value. The manual-play
/// route accepts only `manual`.
pub const RUNS_AFTER_FAILURE_WHEN: &str = "always";

/// Create a pipeline job.
///
/// A job is born `pending`, i.e. schedulable the moment it is visible — so a
/// caller building several of them writes through a transaction and lets the
/// commit publish them all at once (see [`create_pipeline`]).
// Wide by design: mirrors the pipeline_job column set (a params struct would just
// re-list the same fields with no call-site clarity gain).
#[allow(clippy::too_many_arguments)]
pub async fn create_job(
    db: &impl ConnectionTrait,
    stage_id: i64,
    name: &str,
    script: &str,
    image: Option<&str>,
    tags: Option<&str>,
    variables: Option<&str>,
    cache_key: Option<&str>,
    cache_paths: Option<&str>,
    artifacts: Option<&str>,
    allow_failure: bool,
    timeout_seconds: Option<i64>,
    when_condition: Option<&str>,
    if_condition: Option<&str>,
) -> Result<pipeline_job::Model> {
    let when_condition = when_condition.unwrap_or(DEFAULT_JOB_WHEN);
    // A stage that is not there is refused by the insert.
    let repo_id: Option<i64> = pipeline_stage::Entity::find_by_id(stage_id)
        .join(
            JoinType::InnerJoin,
            pipeline_stage::Relation::Pipeline.def(),
        )
        .select_only()
        .column(pipeline::Column::RepoId)
        .into_tuple()
        .one(db)
        .await
        .context("db: find the repository of a new job")?;
    let model = pipeline_job::ActiveModel {
        stage_id: Set(stage_id),
        repo_id: Set(repo_id),
        name: Set(name.to_string()),
        script: Set(script.to_string()),
        variables: Set(variables.map(str::to_string)),
        cache_key: Set(cache_key.map(str::to_string)),
        cache_paths: Set(cache_paths.map(str::to_string)),
        artifacts: Set(artifacts.map(str::to_string)),
        allow_failure: Set(allow_failure),
        timeout_seconds: Set(timeout_seconds),
        when_condition: Set(when_condition.to_string()),
        if_condition: Set(if_condition.map(str::to_string)),
        environment_id: Set(None),
        environment_name: Set(None),
        environment_url: Set(None),
        in_place_of: Set(None),
        image: Set(image.map(|s| s.to_string())),
        status: Set(if when_condition == "manual" {
            "manual".to_string()
        } else {
            "pending".to_string()
        }),
        tags: Set(tags.map(|s| s.to_string())),
        exit_code: Set(None),
        log: Set(None),
        log_length: Set(0),
        started_at: Set(None),
        finished_at: Set(None),
        ..Default::default()
    };
    let result = model.insert(db).await.context("db: create job")?;
    Ok(result)
}

/// Record the name an Actions job is shown under (`jobs.<id>.name`, rendered
/// for its variant), beside the job's own name.
pub async fn set_job_display_name(
    db: &impl ConnectionTrait,
    job_id: i64,
    display_name: &str,
) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::DisplayName, Expr::value(display_name))
        .exec(db)
        .await
        .context("db: write job display name")?;
    Ok(())
}

/// Atomically release a manual job for execution. Returns false if another
/// request already released it or the job is not manual.
pub async fn play_manual_job(db: &impl ConnectionTrait, id: i64) -> Result<bool> {
    let now = chrono::Utc::now().naive_utc();
    let result = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(id))
        .filter(pipeline_job::Column::Status.eq("manual"))
        .filter(pipeline_job::Column::WhenCondition.eq("manual"))
        .col_expr(pipeline_job::Column::Status, Expr::value("pending"))
        .col_expr(
            pipeline_job::Column::RunnerId,
            Expr::value(sea_orm::Value::BigInt(None)),
        )
        .col_expr(
            pipeline_job::Column::MaskSecretsEncrypted,
            Expr::value(Option::<String>::None),
        )
        .col_expr(pipeline_job::Column::UpdatedAt, Expr::value(now))
        .exec(db)
        .await
        .context("db: play manual job")?;
    Ok(result.rows_affected == 1)
}

/// Release a manual job and resume its stage and pipeline as one transition.
/// `false` when there is nothing to release: the pipeline does not wait at this
/// stage, not yet or no longer, or the job is not manual. [`MergeGroupOver`] when
/// it waits there in vain.
///
/// The job status is the scheduler-visible child of the stage and pipeline.
/// Publishing it first would make a failed parent update impossible to repair
/// by retrying the original play request: the job would no longer be manual.
pub async fn play_manual_job_and_resume_pipeline_chain(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    job_id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("release a manual pipeline job", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin manual job release transaction")?;

        let transition = async {
            if !lock_graph_at_gate(&tx, stage_id, pipeline_id, "manual", "manual job release")
                .await?
                || !play_manual_job(&tx, job_id).await?
            {
                return Ok(false);
            }
            resume_pipeline_state_chain_in_transaction(&tx, pipeline_id, stage_id, "manual", true)
                .await?;
            Ok(true)
        }
        .await;

        match transition {
            Ok(released) => {
                tx.commit()
                    .await
                    .context("db: commit manual job release transaction")?;
                Ok(released)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        stage_id,
                        job_id,
                        error = %format!("{rollback_error:#}"),
                        "manual job release failed and its transaction could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// Result of releasing one protected-environment job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApprovalRelease {
    pub released: bool,
    pub resumed_pipeline: bool,
}

/// Release an approved job, and resume its graph if that waits for a person.
/// Nothing is released before the pipeline has [come to](waits_at_stage) the job's
/// stage. [`MergeGroupOver`] when it waits there in vain.
///
/// As on GitHub the job waits neither for the others of its stage nor for their
/// approvals. One of them may wait for the concurrency group this one holds.
pub async fn release_approved_job_and_resume_approval_chain(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    job_id: i64,
) -> Result<ApprovalRelease> {
    crate::contention::retry_transaction("release an approved pipeline job", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin approved job release transaction")?;

        let transition = async {
            // Distinct approval jobs can be released concurrently, and a runner may
            // be about to park the stage. Whether it is parked is read under the
            // lock of the pipeline, so exactly one of them brings a runner to a
            // parked one. SeaQuery omits FOR UPDATE on SQLite; the pipeline lock is
            // an UPDATE there and provides serialization.
            let released = lock_graph_at_gate(
                &tx,
                stage_id,
                pipeline_id,
                "waiting_approval",
                "approved job release",
            )
            .await?
                && crate::ops::ci_environment_ops::release_approved_job(&tx, job_id).await?;
            if !released {
                return Ok(ApprovalRelease {
                    released: false,
                    resumed_pipeline: false,
                });
            }

            let resumed_pipeline = get_stage_by_id(&tx, stage_id)
                .await?
                .is_some_and(|stage| stage.status == "waiting_approval");
            if resumed_pipeline {
                resume_pipeline_state_chain_in_transaction(
                    &tx,
                    pipeline_id,
                    stage_id,
                    "waiting_approval",
                    false,
                )
                .await?;
            }
            Ok(ApprovalRelease {
                released: true,
                resumed_pipeline,
            })
        }
        .await;

        match transition {
            Ok(release) => {
                tx.commit()
                    .await
                    .context("db: commit approved job release transaction")?;
                Ok(release)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        stage_id,
                        job_id,
                        error = %format!("{rollback_error:#}"),
                        "approved job release failed and its transaction could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// The row every graph transition takes first.
///
/// One definition because the *order* is the invariant: a transition that
/// locked a stage before its pipeline would deadlock against every other one,
/// and there is nothing in a second copy of these four lines to make that
/// visible.
///
/// # The order of locks
///
/// Every transaction that locks more than one of these rows locks them in this
/// order, and leaves out the ones it does not need:
///
/// 0. the concurrency group somebody joins, and then the pipelines in it by id
///    (`pipeline_concurrency_ops`);
/// 1. the agent run ([`lock_run`](super::agent_run_ops::lock_run)); the tokens
///    of its attempts are written under that lock, wherever they come;
/// 2. the pipeline, here;
/// 3. its stages, by id;
/// 4. its jobs, by id, with their steps and logs;
/// 5. the runner.
///
/// So a claim that hands a token out locks the run before the job it claims
/// ([`assign_agent_job`]), and one that may end an agent run's pipeline locks
/// that before the job ([`requeue_job`], [`fail_agent_run_job`]). Two that took
/// a job and its run the opposite ways round waited for each other until the
/// server killed one (card_056a2d510411). A claim of any other job locks the
/// job, then the runner, and needs nothing before them.
async fn lock_pipeline_for_transition(
    tx: &impl ConnectionTrait,
    pipeline_id: i64,
    transition: &'static str,
) -> Result<pipeline::Model> {
    // SQLite ignores SELECT FOR UPDATE. Make this the transaction's first
    // statement so it takes the writer slot before a read snapshot can become
    // stale; competing transitions then wait under busy_timeout and re-read
    // the graph after the previous writer commits.
    if tx.get_database_backend() == DbBackend::Sqlite {
        pipeline::Entity::update_many()
            .filter(pipeline::Column::Id.eq(pipeline_id))
            .col_expr(
                pipeline::Column::Status,
                Expr::col(pipeline::Column::Status),
            )
            .exec(tx)
            .await
            .with_context(|| format!("db: lock SQLite pipeline for {transition}"))?;
    }
    pipeline::Entity::find_by_id(pipeline_id)
        .lock_exclusive()
        .one(tx)
        .await
        .with_context(|| format!("db: lock pipeline for {transition}"))?
        .ok_or_else(|| anyhow::anyhow!("pipeline {pipeline_id} not found for {transition}"))
}

pub(crate) async fn lock_graph_for_stage_transition(
    tx: &DatabaseTransaction,
    stage_id: i64,
    pipeline_id: i64,
    transition: &'static str,
) -> Result<pipeline_stage::Model> {
    lock_pipeline_for_transition(tx, pipeline_id, transition).await?;
    let stage = pipeline_stage::Entity::find_by_id(stage_id)
        .lock_exclusive()
        .one(tx)
        .await
        .with_context(|| format!("db: lock pipeline stage for {transition}"))?
        .ok_or_else(|| anyhow::anyhow!("pipeline stage {stage_id} not found for {transition}"))?;
    if stage.pipeline_id != pipeline_id {
        anyhow::bail!(
            "pipeline stage {stage_id} belongs to pipeline {}, not {pipeline_id}, during {transition}",
            stage.pipeline_id
        );
    }
    Ok(stage)
}

/// The statuses of a stage or a pipeline that waits for a person.
const GATE_STATUSES: [&str; 2] = ["manual", "waiting_approval"];

/// Whether a stage or a pipeline with this status waits for a person.
pub(crate) fn is_at_gate(status: &str) -> bool {
    GATE_STATUSES.contains(&status)
}

/// Whether a pipeline with `stages` and this status waits for a person at
/// `stage_id`, whose jobs wait in the status `gate`.
///
/// A job has that status from the moment the pipeline is created, so it does not
/// say where the pipeline stands; its stage has it once the pipeline has come
/// there. Releasing a job of a stage further on sent the pipeline on past the
/// one it was waiting at (card_6bb25e072b49).
///
/// v0.4.6 gave the status to every stage of gates at once, and to the pipeline
/// that of the last of them, with stages ahead that nothing has run. No runner
/// is given a job of such a pipeline, so it goes on only from here: at the first
/// stage that waits for a person, whatever is unfinished before it and whichever
/// gate the pipeline shows. The stages before it still run first
/// ([`stage_is_reached`]). A pipeline that was sent on past a stage shows no gate
/// at all; it waits at that stage once everything ahead has finished.
///
/// A job that waits for an approval may have it as soon as its stage is reached,
/// while others of the stage are at work or wait: the stage shows the gate only when
/// they are done, and one of them may wait for the concurrency group of this job.
pub fn waits_at_stage(
    pipeline_status: &str,
    stages: &[pipeline_stage::Model],
    stage_id: i64,
    gate: &str,
) -> bool {
    let has_finished_ahead_of = |stage: &pipeline_stage::Model| {
        stages
            .iter()
            .filter(|ahead| ahead.stage_order < stage.stage_order)
            .all(|ahead| is_finished_pipeline_work(&ahead.status))
    };
    if gate == "waiting_approval"
        && is_runnable_pipeline(pipeline_status)
        && stages.iter().any(|stage| {
            stage.id == stage_id
                && is_active_pipeline_work(&stage.status)
                && has_finished_ahead_of(stage)
        })
    {
        return true;
    }
    let Some(first) = stages
        .iter()
        .filter(|stage| is_at_gate(&stage.status))
        .min_by_key(|stage| stage.stage_order)
    else {
        return false;
    };
    let has_come_there = is_at_gate(pipeline_status)
        || is_active_pipeline_work(pipeline_status) && has_finished_ahead_of(first);
    has_come_there && first.id == stage_id && first.status == gate
}

/// [`lock_graph_for_stage_transition`], and whether the locked pipeline
/// [waits at](waits_at_stage) the stage. Every transition that moves a stage or
/// the pipeline takes the same lock first, so the answer holds until `tx` ends.
///
/// [`MergeGroupOver`] when it does and nothing can come of it. The entry of the
/// merge queue is read and not locked: whoever ends it cancels this pipeline too,
/// and waits for this lock to do so.
async fn lock_graph_at_gate(
    tx: &DatabaseTransaction,
    stage_id: i64,
    pipeline_id: i64,
    gate: &str,
    transition: &'static str,
) -> Result<bool> {
    lock_graph_for_stage_transition(tx, stage_id, pipeline_id, transition).await?;
    // Both are read under the lock: only locking reads came before them, so the
    // snapshot MySQL answers from is not older than it.
    let pipeline = get_pipeline(tx, pipeline_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("pipeline {pipeline_id} not found for {transition}"))?;
    let stages = list_stages_by_pipeline(tx, pipeline_id).await?;
    if !waits_at_stage(&pipeline.status, &stages, stage_id, gate) {
        return Ok(false);
    }
    if merge_group_is_over(tx, &pipeline).await? {
        return Err(MergeGroupOver.into());
    }
    Ok(true)
}

/// Send the pipeline on from the gate it waits at. The caller has found it there
/// under the lock ([`lock_graph_at_gate`]), so both rows are there to update.
async fn resume_pipeline_state_chain_in_transaction(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    stage_id: i64,
    from_status: &'static str,
    clear_finished_at: bool,
) -> Result<()> {
    let mut stage_update = pipeline_stage::Entity::update_many()
        .filter(pipeline_stage::Column::Id.eq(stage_id))
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .filter(pipeline_stage::Column::Status.eq(from_status))
        .col_expr(pipeline_stage::Column::Status, Expr::value("pending"));
    let mut pipeline_update = pipeline::Entity::update_many()
        .filter(pipeline::Column::Id.eq(pipeline_id))
        .filter(pipeline::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .col_expr(pipeline::Column::Status, Expr::value("pending"));
    if clear_finished_at {
        let never = || Expr::value(sea_orm::Value::ChronoDateTime(None));
        stage_update = stage_update.col_expr(pipeline_stage::Column::FinishedAt, never());
        pipeline_update = pipeline_update.col_expr(pipeline::Column::FinishedAt, never());
    }
    let stages = stage_update
        .exec(db)
        .await
        .with_context(|| format!("db: resume {from_status} stage"))?
        .rows_affected;
    let pipelines = pipeline_update
        .exec(db)
        .await
        .with_context(|| format!("db: resume {from_status} pipeline"))?
        .rows_affected;
    if (stages, pipelines) != (1, 1) {
        anyhow::bail!(
            "db: resuming pipeline {pipeline_id} from its {from_status} stage {stage_id} changed \
             {stages} stages and {pipelines} pipelines"
        );
    }
    Ok(())
}

/// Get a job by ID.
pub async fn get_job(db: &impl ConnectionTrait, id: i64) -> Result<Option<pipeline_job::Model>> {
    pipeline_job::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: get job")
}

/// [`get_job`] without what the job logged: `log` is `None`, whatever the row has.
///
/// The log of a finished attempt may have eight megabytes, and most of who asks for a
/// job wants its status, its runner or its stage. This is what they ask for.
pub async fn get_job_without_log(
    db: &impl ConnectionTrait,
    id: i64,
) -> Result<Option<pipeline_job::Model>> {
    without_log(pipeline_job::Entity::find_by_id(id))
        .one(db)
        .await
        .context("db: get job without its log")
}

/// The rows `jobs` selects, each with `None` for its log.
pub(crate) fn without_log(jobs: Select<pipeline_job::Entity>) -> Select<pipeline_job::Entity> {
    jobs.select_only()
        .columns(
            pipeline_job::Column::iter()
                .filter(|column| !matches!(column, pipeline_job::Column::Log)),
        )
        .expr_as(Expr::cust("NULL"), pipeline_job::Column::Log.as_str())
}

/// Finalize a CI job-token proof while the job can still speak for its run.
///
/// The caller has already checked the job's stage, pipeline and repository
/// binding. This conditional self-assignment is the final lifecycle boundary:
/// it contends with cancellation/completion and cascade deletion after those
/// reads, then returns the fresh job from the same retryable transaction.
/// `None` is a typed lifecycle loss; database failure remains `Err`.
///
/// The self-assignment is deliberate. It takes the row write lock without
/// claiming that token use edited the job. MySQL may report zero affected rows
/// for it, so the scoped re-read — not `rows_affected` alone — is the portable
/// success test.
///
/// The job comes without its log: `log` is `None`, whatever the row has
/// ([`get_job_without_log`]).
pub async fn finalize_ci_job_token_job(
    db: &DatabaseConnection,
    id: i64,
) -> Result<Option<pipeline_job::Model>> {
    const TOKEN_BEARING_STATUSES: [&str; 2] = ["assigned", "running"];

    crate::contention::retry_transaction("CI job-token lifecycle finalization", || async move {
        let transaction = db
            .begin()
            .await
            .context("db: begin CI job-token lifecycle finalization")?;
        let result: Result<Option<pipeline_job::Model>> = async {
            let update = pipeline_job::Entity::update_many()
                .col_expr(
                    pipeline_job::Column::Status,
                    Expr::col(pipeline_job::Column::Status),
                )
                .filter(pipeline_job::Column::Id.eq(id))
                .filter(pipeline_job::Column::Status.is_in(TOKEN_BEARING_STATUSES))
                .exec(&transaction)
                .await
                .context("db: finalize CI job-token lifecycle")?;

            match update.rows_affected {
                0 | 1 => without_log(pipeline_job::Entity::find_by_id(id))
                    .filter(pipeline_job::Column::Status.is_in(TOKEN_BEARING_STATUSES))
                    .one(&transaction)
                    .await
                    .context("db: find job after CI job-token lifecycle finalization"),
                rows => anyhow::bail!(
                    "db: CI job-token lifecycle finalization affected {rows} rows for job {id}"
                ),
            }
        }
        .await;

        match result {
            Ok(job) => {
                transaction
                    .commit()
                    .await
                    .context("db: commit CI job-token lifecycle finalization")?;
                Ok(job)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error).context(format!(
                        "db: roll back CI job-token lifecycle finalization: {rollback_error}"
                    ));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Replace the log of a job's current attempt, streamed chunks included. What
/// earlier attempts of the job left stays before it.
///
/// A log chunk is direct evidence that the owning runner is still executing
/// this job. Keeping `updated_at` in the same write prevents the watchdog from
/// handing a healthy, long-running job to a second runner.
pub async fn update_job_log(db: &DatabaseConnection, id: i64, log: &str) -> Result<()> {
    let tx = db.begin().await.context("db: begin job log replacement")?;
    // MySQL reports changed rows, not matched rows. Replacing the same log
    // twice within one timestamp tick must still be acknowledged as success.
    let locked = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(id))
        .filter(pipeline_job::Column::LogRemovedAt.is_null())
        .col_expr(
            pipeline_job::Column::LogLength,
            Expr::col(pipeline_job::Column::LogLength).add(1),
        )
        .col_expr(
            pipeline_job::Column::UpdatedAt,
            Expr::value(chrono::Utc::now().naive_utc()),
        )
        .exec(&tx)
        .await
        .context("db: lock job for log replacement")?;
    if locked.rows_affected != 1 {
        return Err(no_log_to_write(&tx, id).await);
    }
    replace_attempt_log(&tx, id, log).await?;
    tx.commit()
        .await
        .context("db: commit job log replacement")?;
    Ok(())
}

/// Make `log` the whole log of the job's current attempt. The caller has
/// written to the job's row in this transaction, so nobody appends meanwhile.
///
/// The text of earlier attempts ends at `log_kept` and is not touched: a
/// reader that followed it keeps its offset. A job on its first attempt has
/// none, and its log is the column alone.
///
/// Its live log is over with it: a piece that comes later is refused.
async fn replace_attempt_log(db: &impl ConnectionTrait, id: i64, log: &str) -> Result<()> {
    let log = &*storable_output(log);
    let kept = pipeline_job::Entity::find_by_id(id)
        .select_only()
        .column(pipeline_job::Column::LogKept)
        .into_tuple::<i64>()
        .one(db)
        .await
        .context("db: read what earlier attempts logged")?
        .ok_or_else(|| anyhow::anyhow!("job {id} disappeared during log replacement"))?;
    job_log_chunk::Entity::delete_many()
        .filter(job_log_chunk::Column::JobId.eq(id))
        .filter(job_log_chunk::Column::StartOffset.gte(kept))
        .exec(db)
        .await
        .context("db: delete replaced job log chunks")?;
    let mut update = pipeline_job::Entity::update_many().filter(pipeline_job::Column::Id.eq(id));
    let length = if kept == 0 {
        update = update.col_expr(pipeline_job::Column::Log, Expr::value(log));
        i64::try_from(log.chars().count())?
    } else {
        write_log_chunks(db, id, kept, log).await?
    };
    update
        .col_expr(pipeline_job::Column::LogLength, Expr::value(length))
        .col_expr(
            pipeline_job::Column::LiveLogNext,
            Expr::value(LIVE_LOG_IS_OVER),
        )
        .exec(db)
        .await
        .context("db: replace job log")?;
    Ok(())
}

/// The log of the job was deleted, being older than its repository keeps logs. What
/// a runner sends after that is not stored: the job would seem to have logged only
/// that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the log of the job was deleted")]
pub struct LogIsDeleted;

/// Why the row of job `id` was not there to be locked for writing into its log.
async fn no_log_to_write(db: &impl ConnectionTrait, id: i64) -> anyhow::Error {
    let job = pipeline_job::Entity::find_by_id(id)
        .select_only()
        .column(pipeline_job::Column::Id)
        .into_tuple::<i64>()
        .one(db)
        .await
        .context("db: look for a job whose log is written");
    match job {
        Ok(Some(_)) => LogIsDeleted.into(),
        Ok(None) => anyhow::anyhow!("job {id} not found"),
        Err(error) => error,
    }
}

/// Store `text` as the job's log from the character `offset` on; the offset it
/// ends at. The caller holds the job's row and writes the new length.
async fn write_log_chunks(
    db: &impl ConnectionTrait,
    id: i64,
    offset: i64,
    text: &str,
) -> Result<i64> {
    // MySQL TEXT has a 64 KiB byte ceiling. Keep every row well below it,
    // including for a single upload at the HTTP route's 8 MiB ceiling.
    const MAX_CHUNK_BYTES: usize = 32 * 1024;
    let mut end_offset = offset;
    let mut rest = text;
    while !rest.is_empty() {
        let mut bytes = rest.len().min(MAX_CHUNK_BYTES);
        while !rest.is_char_boundary(bytes) {
            bytes -= 1;
        }
        let part = &rest[..bytes];
        let next = end_offset
            .checked_add(i64::try_from(part.chars().count())?)
            .context("job log character offset overflow")?;
        job_log_chunk::ActiveModel {
            job_id: Set(id),
            start_offset: Set(end_offset),
            end_offset: Set(next),
            content: Set(part.to_owned()),
        }
        .insert(db)
        .await
        .context("db: insert job log chunk")?;
        end_offset = next;
        rest = &rest[bytes..];
    }
    Ok(end_offset)
}

/// Append one segment without reading or rewriting earlier log text.
/// The row update takes the per-job write lock before reading its length, so
/// concurrent servers cannot allocate the same character offset.
pub async fn append_job_log(db: &DatabaseConnection, id: i64, text: &str) -> Result<()> {
    append_job_log_text(db, id, text).await
}

/// [`pipeline_job::Model::live_log_next`] of an attempt whose live log takes no
/// more: its whole log is there, or the live one could not go on.
pub const LIVE_LOG_IS_OVER: i64 = -1;

/// What became of a piece of a live log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveLogPiece {
    Written,
    /// It is the last one that was written.
    WrittenBefore,
    /// The live log goes on with another piece, or it is over: the job's whole log
    /// is there, the job has ended, or this attempt of it has.
    Refused,
}

/// The attempt of a job that its live log is of, while it runs.
fn attempt_under_way(id: i64, attempt: i64) -> Condition {
    Condition::all()
        .add(pipeline_job::Column::Id.eq(id))
        .add(pipeline_job::Column::Attempt.eq(attempt))
        .add(pipeline_job::Column::Status.is_in(["assigned", "running"]))
}

/// Those of `jobs` that a runner is on.
pub async fn jobs_under_way(
    db: &DatabaseConnection,
    jobs: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(pipeline_job::Column::Id.is_in(jobs.iter().copied()))
        .filter(pipeline_job::Column::Status.is_in(["assigned", "running"]))
        .into_tuple::<i64>()
        .all(db)
        .await
        .map(|found| found.into_iter().collect())
        .context("db: ask which jobs run")
}

/// Write piece `number` of the live log of `attempt`, exactly as given: it may
/// begin and end in the middle of a line (card_e925c7cedd46).
///
/// The number is asked for and moved on by the one write to the job's row, so of
/// two servers one writes the piece, and neither does once the job has its whole
/// log or has ended.
pub async fn stream_job_log(
    db: &DatabaseConnection,
    id: i64,
    attempt: i64,
    number: i64,
    text: &str,
) -> Result<LiveLogPiece> {
    let text = &*storable_output(text);
    crate::contention::retry_transaction("write a piece of a live log", || async move {
        let next = number.checked_add(1).context("live log piece number")?;
        let going_on = pipeline_job::Column::LiveLogNext.eq(number);
        if append_live_text(
            db,
            attempt_under_way(id, attempt).add(going_on),
            id,
            next,
            text,
        )
        .await?
        {
            return Ok(LiveLogPiece::Written);
        }
        Ok(if live_log_goes_on_with(db, id, attempt, next).await? {
            LiveLogPiece::WrittenBefore
        } else {
            LiveLogPiece::Refused
        })
    })
    .await
}

/// Whether the live log of `attempt` goes on with piece `number`.
pub async fn live_log_goes_on_with(
    db: &impl ConnectionTrait,
    id: i64,
    attempt: i64,
    number: i64,
) -> Result<bool> {
    Ok(pipeline_job::Entity::find()
        .filter(attempt_under_way(id, attempt))
        .filter(pipeline_job::Column::LiveLogNext.eq(number))
        .count(db)
        .await
        .context("db: ask which piece a live log goes on with")?
        > 0)
}

/// End the live log of `attempt` before the job ends, with `why` in its last line.
/// The text written; `None` when it was over already.
pub async fn end_live_job_log(
    db: &DatabaseConnection,
    id: i64,
    attempt: i64,
    why: &str,
) -> Result<Option<String>> {
    // Nobody knows here whether the last piece ended its line.
    let text = &format!("\n[plombir-git] {why}\n");
    crate::contention::retry_transaction("end a live log", || async move {
        let open = pipeline_job::Column::LiveLogNext.ne(LIVE_LOG_IS_OVER);
        let of_the_attempt = attempt_under_way(id, attempt).add(open);
        append_live_text(db, of_the_attempt, id, LIVE_LOG_IS_OVER, text)
            .await
            .map(|ended| ended.then(|| text.clone()))
    })
    .await
}

/// Append `text` to the log of the job `held` finds, and have its live log go on
/// with `next`. `false` when `held` finds none. The job's row is written once.
async fn append_live_text(
    db: &DatabaseConnection,
    held: Condition,
    id: i64,
    next: i64,
    text: &str,
) -> Result<bool> {
    let characters = i64::try_from(text.chars().count())?;
    let tx = db.begin().await.context("db: begin a live log piece")?;
    // It locks the row, so the offset read after it is this piece's alone.
    let moved_on = pipeline_job::Entity::update_many()
        .filter(held)
        .col_expr(pipeline_job::Column::LiveLogNext, Expr::value(next))
        .col_expr(
            pipeline_job::Column::LogLength,
            Expr::col(pipeline_job::Column::LogLength).add(characters),
        )
        .col_expr(
            pipeline_job::Column::UpdatedAt,
            Expr::value(chrono::Utc::now().naive_utc()),
        )
        .exec(&tx)
        .await
        .context("db: move a live log on")?;
    if moved_on.rows_affected != 1 {
        tx.rollback().await.context("db: leave a live log alone")?;
        return Ok(false);
    }
    if !text.is_empty() {
        let end = pipeline_job::Entity::find_by_id(id)
            .select_only()
            .column(pipeline_job::Column::LogLength)
            .into_tuple::<i64>()
            .one(&tx)
            .await
            .context("db: read where a live log ends")?
            .ok_or_else(|| anyhow::anyhow!("job {id} disappeared during a live log piece"))?;
        write_log_chunks(&tx, id, end - characters, text).await?;
    }
    tx.commit().await.context("db: commit a live log piece")?;
    Ok(true)
}

/// Which attempt of the job runs now.
pub async fn attempt_of_job(db: &impl ConnectionTrait, id: i64) -> Result<i64> {
    pipeline_job::Entity::find_by_id(id)
        .select_only()
        .column(pipeline_job::Column::Attempt)
        .into_tuple::<i64>()
        .one(db)
        .await
        .context("db: read the attempt of a job")?
        .ok_or_else(|| anyhow::anyhow!("job {id} not found"))
}

/// What a job printed, as every backend can store it: PostgreSQL's `text` has
/// no NUL, and one byte of a binary on the output must not cost the job its
/// log. Character for character, so an offset means the same in both.
pub(super) fn storable_output(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\0') {
        text.replace('\0', "\u{fffd}").into()
    } else {
        text.into()
    }
}

async fn append_job_log_text<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    id: i64,
    text: &str,
) -> Result<()> {
    let tx = db.begin().await.context("db: begin job log append")?;
    append_job_log_in_transaction(&tx, id, text).await?;
    tx.commit().await.context("db: commit job log append")?;
    Ok(())
}

/// Say in the log of a job that is ended for `reason` why it is: after what this
/// attempt has logged, or alone. In the caller's transaction.
pub(crate) async fn log_reason_of_end(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    reason: &str,
) -> Result<()> {
    // The live log is in pieces, and `job.log` has none of it. The row is locked
    // by what ended the job, so nothing was added since.
    let (length, kept) = pipeline_job::Entity::find_by_id(job.id)
        .select_only()
        .column(pipeline_job::Column::LogLength)
        .column(pipeline_job::Column::LogKept)
        .into_tuple::<(i64, i64)>()
        .one(db)
        .await
        .context("db: read how much a job has logged")?
        .with_context(|| format!("job {} disappeared while it was ended", job.id))?;
    if length > kept {
        append_job_log_in_transaction(db, job.id, reason).await
    } else {
        replace_attempt_log(db, job.id, reason).await
    }
}

async fn append_job_log_in_transaction(
    db: &impl ConnectionTrait,
    id: i64,
    text: &str,
) -> Result<()> {
    let text = &*storable_output(text);
    let now = chrono::Utc::now().naive_utc();
    let updated = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(id))
        .filter(pipeline_job::Column::LogRemovedAt.is_null())
        .col_expr(
            pipeline_job::Column::LogLength,
            Expr::col(pipeline_job::Column::LogLength).add(1),
        )
        .col_expr(pipeline_job::Column::UpdatedAt, Expr::value(now))
        .exec(db)
        .await
        .context("db: lock job for log append")?;
    if updated.rows_affected != 1 {
        return Err(no_log_to_write(db, id).await);
    }
    let old_length = pipeline_job::Entity::find_by_id(id)
        .select_only()
        .column(pipeline_job::Column::LogLength)
        .into_tuple::<i64>()
        .one(db)
        .await
        .context("db: read job log length")?
        .ok_or_else(|| anyhow::anyhow!("job {id} disappeared during log append"))?
        - 1;
    let mut end_offset = old_length;
    if !text.is_empty() {
        let content = if old_length == 0 {
            text.to_owned()
        } else {
            format!("\n{text}")
        };
        end_offset = write_log_chunks(db, id, old_length, &content).await?;
    }
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(id))
        .col_expr(pipeline_job::Column::LogLength, Expr::value(end_offset))
        .exec(db)
        .await
        .context("db: advance job log length")?;
    Ok(())
}

/// List jobs for a stage without what they logged ([`get_job_without_log`]).
pub async fn list_jobs_by_stage_without_logs(
    db: &impl ConnectionTrait,
    stage_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    let mut jobs = without_log(pipeline_job::Entity::find())
        .filter(pipeline_job::Column::StageId.eq(stage_id))
        .all(db)
        .await
        .context("db: list jobs by stage without their logs")?;
    jobs.sort_by_key(pipeline_job::Model::place);
    Ok(jobs)
}

/// Fields used by the frequently polled pipeline detail. The log column is
/// deliberately absent from the SELECT; one running job can hold megabytes.
#[derive(Debug, FromQueryResult)]
pub struct PipelineJobSummary {
    pub id: i64,
    pub in_place_of: Option<i64>,
    pub stage_id: i64,
    pub name: String,
    pub display_name: Option<String>,
    pub image: Option<String>,
    pub script: String,
    pub when_condition: String,
    pub if_condition: Option<String>,
    pub allow_failure: bool,
    pub timeout_seconds: Option<i64>,
    pub environment_id: Option<i64>,
    pub environment_name: Option<String>,
    pub environment_url: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub has_log: bool,
    pub log_removed_at: Option<chrono::NaiveDateTime>,
    pub started_at: Option<chrono::NaiveDateTime>,
    pub finished_at: Option<chrono::NaiveDateTime>,
}

/// Fetch every stage's job in one query, without materialising log bodies.
pub async fn list_job_summaries_by_stage_ids(
    db: &impl ConnectionTrait,
    stage_ids: &[i64],
) -> Result<Vec<PipelineJobSummary>> {
    if stage_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut jobs = job_summaries_query()
        .filter(pipeline_job::Column::StageId.is_in(stage_ids.iter().copied()))
        .into_model::<PipelineJobSummary>()
        .all(db)
        .await
        .context("db: list pipeline job summaries")?;
    jobs.sort_by_key(|job| (job.in_place_of.unwrap_or(job.id), job.id));
    Ok(jobs)
}

pub async fn get_job_summary(
    db: &impl ConnectionTrait,
    job_id: i64,
) -> Result<Option<PipelineJobSummary>> {
    job_summaries_query()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .into_model::<PipelineJobSummary>()
        .one(db)
        .await
        .context("db: get pipeline job summary")
}

fn job_summaries_query() -> Select<pipeline_job::Entity> {
    pipeline_job::Entity::find()
        .select_only()
        .columns([
            pipeline_job::Column::Id,
            pipeline_job::Column::InPlaceOf,
            pipeline_job::Column::StageId,
            pipeline_job::Column::Name,
            pipeline_job::Column::DisplayName,
            pipeline_job::Column::Image,
            pipeline_job::Column::Script,
            pipeline_job::Column::WhenCondition,
            pipeline_job::Column::IfCondition,
            pipeline_job::Column::AllowFailure,
            pipeline_job::Column::TimeoutSeconds,
            pipeline_job::Column::EnvironmentId,
            pipeline_job::Column::EnvironmentName,
            pipeline_job::Column::EnvironmentUrl,
            pipeline_job::Column::Status,
            pipeline_job::Column::ExitCode,
            pipeline_job::Column::LogRemovedAt,
            pipeline_job::Column::StartedAt,
            pipeline_job::Column::FinishedAt,
        ])
        .column_as(Expr::cust("log IS NOT NULL OR log_length > 0"), "has_log")
}

#[derive(Debug, FromQueryResult)]
pub struct JobLogSlice {
    pub stage_id: i64,
    pub content: Option<String>,
    pub total_length: Option<i64>,
    /// When it was deleted for its age, if it was.
    pub log_removed_at: Option<chrono::NaiveDateTime>,
}

/// `limit` characters of the stored base from the zero-based `offset`.
///
/// Built from sea-query's own nodes, so each backend gets its own bind marker:
/// a `?` in a custom expression reaches PostgreSQL as written, a syntax error.
/// The positions are bound as `i32` because PostgreSQL's `substr` takes
/// `integer` and has no `bigint` overload. No backend lets this
/// column hold `i32::MAX` characters, so a position clamped to it still reads
/// past the end.
fn job_log_base_slice(offset: i64, limit: i64) -> SimpleExpr {
    let position = |value: i64| Expr::value(i32::try_from(value).unwrap_or(i32::MAX));
    Func::cust(Alias::new("substr"))
        .arg(Expr::col(pipeline_job::Column::Log))
        .arg(position(offset.saturating_add(1)))
        .arg(position(limit))
        .into()
}

/// Offset and limit count Unicode characters. Fetch the legacy base by SQL
/// substring and only the append-only chunks overlapping the requested range.
pub async fn get_job_log_slice(
    db: &DatabaseConnection,
    job_id: i64,
    offset: i64,
    limit: i64,
) -> Result<Option<JobLogSlice>> {
    #[derive(FromQueryResult)]
    struct BaseSlice {
        stage_id: i64,
        content: Option<String>,
        total_length: i64,
        log_removed_at: Option<chrono::NaiveDateTime>,
    }
    // The base and the chunks must be one snapshot: a full-log replacement
    // deletes the old chunks while changing the base. PostgreSQL's default
    // READ COMMITTED gives each SELECT a different snapshot, so request
    // repeatable reads there (and on MySQL). SQLite already snapshots a read
    // transaction; SeaORM warns if an isolation level is specified for it.
    let tx = if db.get_database_backend() == DbBackend::Sqlite {
        db.begin().await
    } else {
        db.begin_with_config(Some(IsolationLevel::RepeatableRead), None)
            .await
    }
    .context("db: begin job log snapshot")?;
    let Some(base) = pipeline_job::Entity::find_by_id(job_id)
        .select_only()
        .column(pipeline_job::Column::StageId)
        .column(pipeline_job::Column::LogRemovedAt)
        .column_as(job_log_base_slice(offset, limit), "content")
        .column_as(Expr::col(pipeline_job::Column::LogLength), "total_length")
        .into_model::<BaseSlice>()
        .one(&tx)
        .await
        .context("db: read job log base slice")?
    else {
        tx.commit()
            .await
            .context("db: close empty job log snapshot")?;
        return Ok(None);
    };
    let end = Ord::min(offset.saturating_add(limit), base.total_length);
    let mut content = base.content.unwrap_or_default();
    if offset < end {
        let chunks = job_log_chunk::Entity::find()
            .filter(job_log_chunk::Column::JobId.eq(job_id))
            .filter(job_log_chunk::Column::EndOffset.gt(offset))
            .filter(job_log_chunk::Column::StartOffset.lt(end))
            .order_by_asc(job_log_chunk::Column::StartOffset)
            .all(&tx)
            .await
            .context("db: read job log chunks")?;
        for chunk in chunks {
            let first = Ord::max(offset, chunk.start_offset) - chunk.start_offset;
            let last = Ord::min(end, chunk.end_offset) - chunk.start_offset;
            content.extend(
                chunk
                    .content
                    .chars()
                    .skip(usize::try_from(first)?)
                    .take(usize::try_from(last - first)?),
            );
        }
    }
    tx.commit().await.context("db: close job log snapshot")?;
    Ok(Some(JobLogSlice {
        stage_id: base.stage_id,
        content: Some(content),
        total_length: Some(base.total_length),
        log_removed_at: base.log_removed_at,
    }))
}

/// Update job result.
///
/// Connection-agnostic: pipeline creation settles the status of jobs it skips
/// inside the same transaction that wrote them.
pub async fn update_job_result(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    exit_code: Option<i32>,
    log: Option<&str>,
    started_at: Option<chrono::NaiveDateTime>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<()> {
    let mut active = pipeline_job::ActiveModel {
        status: Set(status.to_string()),
        exit_code: Set(exit_code),
        updated_at: Set(Some(chrono::Utc::now().naive_utc())),
        ..Default::default()
    };
    if started_at.is_some() {
        active.started_at = Set(started_at);
    }
    if finished_at.is_some() {
        active.finished_at = Set(finished_at);
    }
    if is_finished_pipeline_work(status) {
        active.live_log_next = Set(LIVE_LOG_IS_OVER);
        active.mask_secrets_encrypted = Set(None);
    }
    // Not `active.update`, which answers with the row, its log included.
    let updated = pipeline_job::Entity::update_many()
        .set(active)
        .filter(pipeline_job::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: update job result")?;
    anyhow::ensure!(updated.rows_affected == 1, "job {id} not found");
    if is_finished_pipeline_work(status) {
        let at = finished_at.unwrap_or_else(|| chrono::Utc::now().naive_utc());
        super::pipeline_step_ops::end_open_steps(db, &[id], at).await?;
    }
    if let Some(log) = log {
        replace_attempt_log(db, id, log).await?;
    }
    Ok(())
}

/// Get a stage by ID.
pub async fn get_stage_by_id(
    db: &impl ConnectionTrait,
    id: i64,
) -> Result<Option<pipeline_stage::Model>> {
    pipeline_stage::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: get stage by id")
}

/// List all jobs for a pipeline (across all stages).
pub async fn list_jobs_by_pipeline(
    db: &DatabaseConnection,
    pipeline_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    // First get all stages for this pipeline
    let stages = pipeline_stage::Entity::find()
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .all(db)
        .await
        .context("db: list stages for jobs")?;

    let stage_ids: Vec<i64> = stages.iter().map(|s| s.id).collect();
    if stage_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut jobs = pipeline_job::Entity::find()
        .filter(pipeline_job::Column::StageId.is_in(stage_ids))
        .all(db)
        .await
        .context("db: list jobs by pipeline")?;
    jobs.sort_by_key(pipeline_job::Model::place);
    Ok(jobs)
}

/// [`list_jobs_by_pipeline`] without what the jobs logged ([`get_job_without_log`]).
pub async fn list_jobs_by_pipeline_without_logs(
    db: &DatabaseConnection,
    pipeline_id: i64,
) -> Result<Vec<pipeline_job::Model>> {
    let stages = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_query();
    let mut jobs = without_log(pipeline_job::Entity::find())
        .filter(pipeline_job::Column::StageId.in_subquery(stages))
        .all(db)
        .await
        .context("db: list jobs by pipeline without their logs")?;
    jobs.sort_by_key(pipeline_job::Model::place);
    Ok(jobs)
}

/// The name and the status of every job of a pipeline, without the rest of their
/// rows: with their logs those can be megabytes each.
pub async fn job_names_and_statuses(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<Vec<(String, String)>> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Name)
        .column(pipeline_job::Column::Status)
        .join(
            JoinType::InnerJoin,
            pipeline_job::Relation::PipelineStage.def(),
        )
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: read the names and statuses of the jobs of a pipeline")
}

/// How many jobs a pipeline has, and how many bytes their rows hold of what
/// its workflows said: neither what the jobs logged nor what they left.
pub async fn size_of_graph(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<(u64, u64)> {
    use pipeline_job::Column;
    use sea_orm::sea_query::ColumnType;

    let backend = db.get_database_backend();
    let texts = Column::iter()
        .filter(|column| {
            matches!(
                column.def().get_column_type(),
                ColumnType::Text | ColumnType::String(_)
            ) && !matches!(
                column,
                Column::Log | Column::Outputs | Column::MaskSecretsEncrypted
            )
        })
        .map(|column| {
            let text = Expr::col((pipeline_job::Entity, column));
            super::aggregate::bytes_of(backend, text)
        })
        .reduce(|sum, bytes| sum.add(bytes))
        .unwrap_or_else(|| Expr::val(0));
    let (jobs, bytes) = pipeline_job::Entity::find()
        .inner_join(pipeline_stage::Entity)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .select_only()
        .column_as(Column::Id.count(), "jobs")
        .column_as(super::aggregate::sum_i64_of(backend, texts), "bytes")
        .into_tuple::<(i64, Option<i64>)>()
        .one(db)
        .await
        .context("db: measure the jobs of a pipeline")?
        .unwrap_or_default();
    let count = |number: i64| u64::try_from(number).unwrap_or_default();
    Ok((count(jobs), count(bytes.unwrap_or_default())))
}

/// Which of a commit's pipelines a status-check lookup may consider.
///
/// A commit carries pipelines of every trigger — the pull request's own run,
/// the push of its branch, a manual run — and "the latest of them" is not a
/// verdict about any one: a push pipeline published after the pull request's
/// run used to be what the merge gate judged (card_1d3af3ad4f55).
#[derive(Debug, Clone, Copy)]
pub enum PipelineSelector<'a> {
    /// Only pipelines recorded against this ref (`refs/pull/<n>/head`).
    OnRef(&'a str),
    /// Every pipeline of the commit's CI except those this trigger produced.
    NotTriggeredBy(&'a str),
}

/// Find the latest pipeline for a repo + commit SHA among those `selector`
/// admits. Used by branch protection status checks to verify CI passed.
///
/// An agent run's pipeline is never among them, whatever the selector: it runs
/// an agent, not the commit's CI, and its status is the agent's exit code. One
/// that was green opened the merge red CI held shut, and one that was
/// cancelled shut a merge green CI had opened (card_569b140e762a).
///
/// `id` breaks a tie on `created_at`: two producers of one push can stamp the
/// same instant, and "latest" must not then be whichever row the database
/// happens to return first.
pub async fn find_latest_by_repo_and_commit(
    db: &DatabaseConnection,
    repo_id: i64,
    commit_sha: &str,
    selector: PipelineSelector<'_>,
) -> Result<Option<pipeline::Model>> {
    let query = pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::CommitSha.eq(commit_sha))
        .filter(pipeline::Column::TriggerType.ne(AGENT_RUN_TRIGGER));
    let query = match selector {
        PipelineSelector::OnRef(ref_name) => query.filter(exact::eq(
            db.get_database_backend(),
            pipeline::Column::RefName,
            ref_name,
        )),
        PipelineSelector::NotTriggeredBy(trigger_type) => {
            query.filter(pipeline::Column::TriggerType.ne(trigger_type))
        }
    };
    query
        .order_by_desc(pipeline::Column::CreatedAt)
        .order_by_desc(pipeline::Column::Id)
        .limit(1)
        .one(db)
        .await
        .context("db: find latest pipeline by repo and commit")
}

/// Find the merge-queue pipeline for a repo + speculative merge-group commit.
///
/// The merge queue creates the pipeline before it can record ownership of it on
/// the queue entry, so the two can disagree. The group commit is built
/// deterministically, which makes its SHA the key that finds an already-created
/// pipeline again instead of building a second one (card_55282a865b8e).
/// `trigger_type` is part of the filter because nothing but the queue may be
/// adopted this way.
pub async fn find_merge_group_pipeline(
    db: &impl ConnectionTrait,
    repo_id: i64,
    commit_sha: &str,
) -> Result<Option<pipeline::Model>> {
    pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::CommitSha.eq(commit_sha))
        .filter(pipeline::Column::TriggerType.eq(MERGE_GROUP_TRIGGER))
        .order_by_desc(pipeline::Column::Id)
        .one(db)
        .await
        .context("db: find merge-group pipeline by commit")
}

/// The `trigger_type` of a pipeline that checks a merge group.
pub const MERGE_GROUP_TRIGGER: &str = "merge_group";

/// Whether something of the pipeline has failed that it cannot pass with. A
/// stage does not say so while a job of it waits for a person: it has the status
/// of that gate then, whatever became of the other jobs.
pub async fn has_failed_work(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<bool> {
    let failed_stages = pipeline_stage::Entity::find()
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .filter(pipeline_stage::Column::Status.eq("failed"))
        .count(db)
        .await
        .context("db: look for a failed stage")?;
    if failed_stages > 0 {
        return Ok(true);
    }
    let failed_jobs = pipeline_job::Entity::find()
        .join(
            JoinType::InnerJoin,
            pipeline_job::Relation::PipelineStage.def(),
        )
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .filter(pipeline_job::Column::Status.is_in(UNSUCCESSFUL_OUTCOMES))
        .filter(pipeline_job::Column::AllowFailure.eq(false))
        .count(db)
        .await
        .context("db: look for a failed job")?;
    Ok(failed_jobs > 0)
}

/// Whether `pipeline` checks a merge group that nothing can come of any more:
/// it has failed, or no entry of the merge queue waits for this pipeline. No
/// person lets a job of it go on.
pub async fn merge_group_is_over(
    db: &impl ConnectionTrait,
    pipeline: &pipeline::Model,
) -> Result<bool> {
    Ok(pipeline.trigger_type == MERGE_GROUP_TRIGGER
        && (!super::merge_queue_ops::waits_for_pipeline(db, pipeline).await?
            || has_failed_work(db, pipeline.id).await?))
}

/// A job was not let go on, because [`merge_group_is_over`].
#[derive(Debug)]
pub struct MergeGroupOver;

impl std::fmt::Display for MergeGroupOver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the merge group of the job's pipeline has failed or left the queue")
    }
}

impl std::error::Error for MergeGroupOver {}

// ── Status cascade helpers ──────────────────────────
// After a job finishes, check if its stage is done; if so, update stage status.
// After a stage finishes, check if all stages in the pipeline are done; if so, update pipeline status.

/// What a stage or a pipeline made of `parts`, the statuses of its jobs or
/// stages, comes to, or `None` while one of them is unfinished.
///
/// It is `canceled` when a part was canceled and none has failed: nothing in it
/// is broken, and it is no success either, because something of it did not run.
fn outcome_of<'a>(parts: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let mut outcome = "success";
    for part in parts {
        match part {
            part if is_active_pipeline_work(part) => return None,
            "canceled" if outcome == "success" => outcome = "canceled",
            "failure" | "failed" | "error" => outcome = "failed",
            _ => {}
        }
    }
    Some(outcome)
}

/// What the jobs of a stage come to ([`outcome_of`]). One that failed and was
/// allowed to counts as a success. One that was canceled never does.
pub async fn outcome_of_stage(
    db: &impl ConnectionTrait,
    stage_id: i64,
) -> Result<Option<&'static str>> {
    let statuses = statuses_in_stage(db, stage_id).await?;
    Ok(outcome_of(statuses.iter().map(
        |(status, allow_failure)| match status.as_str() {
            "failure" | "failed" | "error" if *allow_failure => "success",
            status => status,
        },
    )))
}

/// Every status some job of the stage has, with its `allow_failure`, once each. A
/// stage has a thousand jobs at most, and this is asked as each of them goes on:
/// their rows hold their scripts.
async fn statuses_in_stage(
    db: &impl ConnectionTrait,
    stage_id: i64,
) -> Result<Vec<(String, bool)>> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Status)
        .column(pipeline_job::Column::AllowFailure)
        .distinct()
        .filter(pipeline_job::Column::StageId.eq(stage_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: read the statuses of the jobs of a stage")
}

/// If every non-manual job in a stage has finished and a manual job remains,
/// expose the persisted gate on both the stage and pipeline.
///
/// Not before the stages ahead of it have finished: a pipeline that waits for a
/// person is given to no runner, and what is ahead would never run. The end of
/// the last job ahead comes back for the gate ([`pause_at_reached_gate`]).
pub async fn try_pause_stage_at_manual(db: &impl ConnectionTrait, stage_id: i64) -> Result<bool> {
    let statuses = statuses_in_stage(db, stage_id).await?;
    let statuses: Vec<&str> = statuses.iter().map(|(status, _)| status.as_str()).collect();
    let gate_status = if statuses.contains(&"waiting_approval") {
        Some("waiting_approval")
    } else if statuses.contains(&"manual") {
        Some("manual")
    } else {
        None
    };
    let automatic_done = statuses
        .iter()
        .filter(|status| !GATE_STATUSES.contains(status))
        .all(|status| is_finished_pipeline_work(status));
    let Some(gate_status) = gate_status else {
        return Ok(false);
    };
    if !automatic_done {
        return Ok(false);
    }
    let stage = get_stage_by_id(db, stage_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("stage {} not found", stage_id))?;
    let reached = list_stages_by_pipeline(db, stage.pipeline_id)
        .await?
        .iter()
        .filter(|ahead| ahead.stage_order < stage.stage_order)
        .all(|ahead| is_finished_pipeline_work(&ahead.status));
    if !reached || !settle_stage_if_active(db, stage_id, gate_status, None, None).await? {
        return Ok(false);
    }
    settle_pipeline_if_active(db, stage.pipeline_id, gate_status, None, None).await?;
    Ok(true)
}

/// After a stage has ended and its pipeline has not: when all that is left of
/// the stage that comes next waits for a person, say so on it and on the
/// pipeline. A registered runner takes one job at a time and walks no stages,
/// so nobody else would. The runner in the server does it as it gets there.
pub(crate) async fn pause_at_reached_gate(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<()> {
    let next = list_stages_by_pipeline(db, pipeline_id)
        .await?
        .into_iter()
        .filter(|stage| is_active_pipeline_work(&stage.status))
        .min_by_key(|stage| stage.stage_order);
    if let Some(next) = next {
        try_pause_stage_at_manual(db, next.id).await?;
    }
    Ok(())
}

/// After the last gate of a stage has gone and nobody has opened it: send the
/// pipeline on to what comes next, for which it waits for no person. `false` when it
/// has ended, or waits at another gate.
pub(crate) async fn go_on_past_a_gate(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<bool> {
    let is_parked = get_pipeline(db, pipeline_id)
        .await?
        .is_some_and(|pipeline| is_at_gate(&pipeline.status));
    let waits_at_another = || async {
        let stages = list_stages_by_pipeline(db, pipeline_id).await?;
        Ok::<_, anyhow::Error>(stages.iter().any(|stage| is_at_gate(&stage.status)))
    };
    if !is_parked || waits_at_another().await? {
        return Ok(false);
    }
    settle_pipeline_if_active(db, pipeline_id, "pending", None, None).await
}

/// After a job finishes, update stage status if all jobs in the stage are done.
/// Returns the new stage status if updated, or None if not all done.
///
/// `None` also covers "the stage already settled as something else" — a
/// cancellation that landed while this job was executing. The caller must not
/// roll the pipeline up on it: see [`settle_stage_if_active`].
pub async fn try_update_stage(db: &impl ConnectionTrait, stage_id: i64) -> Result<Option<String>> {
    if try_pause_stage_at_manual(db, stage_id).await? {
        return Ok(Some("manual".to_string()));
    }
    let Some(new_status) = outcome_of_stage(db, stage_id).await? else {
        return Ok(None);
    };
    let now = Some(chrono::Utc::now().naive_utc());
    if !settle_stage_if_active(db, stage_id, new_status, None, now).await? {
        return Ok(None);
    }
    if new_status != "success" {
        skip_downstream_stages(db, stage_id).await?;
    }
    Ok(Some(new_status.to_string()))
}

/// Skip what a failed stage leaves unreachable: every unfinished job of the
/// stages after it, except one that runs after a failure
/// ([`RUNS_AFTER_FAILURE_WHEN`]), and every such stage left with nothing to
/// run. A stage that keeps one stays as it is, to be reached once the stages
/// before it have finished ([`stage_is_reached`]).
async fn skip_downstream_stages(db: &impl ConnectionTrait, failed_stage_id: i64) -> Result<()> {
    let Some(failed_stage) = get_stage_by_id(db, failed_stage_id).await? else {
        return Ok(());
    };
    let now = Some(chrono::Utc::now().naive_utc());
    for stage in list_stages_by_pipeline(db, failed_stage.pipeline_id)
        .await?
        .into_iter()
        .filter(|stage| stage.stage_order > failed_stage.stage_order)
    {
        let jobs = list_jobs_by_stage_without_logs(db, stage.id).await?;
        if jobs
            .iter()
            .any(|job| matches!(job.status.as_str(), "assigned" | "running"))
        {
            continue;
        }
        let mut kept = false;
        for job in jobs {
            if is_finished_pipeline_work(&job.status) {
                continue;
            }
            if job.when_condition == RUNS_AFTER_FAILURE_WHEN {
                kept = true;
                continue;
            }
            update_job_result(db, job.id, "skipped", None, None, None, now).await?;
        }
        if !kept && !is_finished_pipeline_work(&stage.status) {
            update_stage_status(db, stage.id, "skipped", None, now).await?;
        }
    }
    Ok(())
}

/// Whether a stage after a failed one still holds a job that runs after a
/// failure — what the in-process runner walks rather than skips.
pub async fn stage_runs_after_failure(db: &impl ConnectionTrait, stage_id: i64) -> Result<bool> {
    Ok(list_jobs_by_stage_without_logs(db, stage_id)
        .await?
        .iter()
        .any(|job| {
            job.when_condition == RUNS_AFTER_FAILURE_WHEN && !is_finished_pipeline_work(&job.status)
        }))
}

/// Whether a pipeline has jobs and every one of them was skipped. One that failed and
/// was allowed to did run.
pub async fn every_job_was_skipped(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<bool> {
    let statuses: Vec<String> = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Status)
        .distinct()
        .join(
            JoinType::InnerJoin,
            pipeline_job::Relation::PipelineStage.def(),
        )
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: look for a job of a pipeline that was not skipped")?;
    Ok(statuses == ["skipped"])
}

/// What a pipeline comes to whose stages came to `outcome`: `skipped` instead of
/// `success` when [`every_job_was_skipped`].
///
/// Said of the pipeline alone. A stage whose jobs were all skipped is stored as a
/// `success`, because only after one does the next stage begin.
pub async fn pipeline_outcome(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    outcome: &'static str,
) -> Result<&'static str> {
    if outcome == "success" && every_job_was_skipped(db, pipeline_id).await? {
        return Ok("skipped");
    }
    Ok(outcome)
}

/// After a stage finishes, update pipeline status if all stages are done
/// ([`outcome_of`], [`pipeline_outcome`]).
///
/// A pipeline that was canceled as a whole stays as it is, and is not answered as
/// one that ended: a late job of it finds every stage done too.
pub async fn try_update_pipeline(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<Option<String>> {
    let stages = list_stages_by_pipeline(db, pipeline_id).await?;
    let Some(outcome) = outcome_of(stages.iter().map(|stage| stage.status.as_str())) else {
        return Ok(None);
    };
    let new_status = pipeline_outcome(db, pipeline_id, outcome).await?;
    // Writing `canceled` over `canceled` would answer that it ended just now.
    if new_status == "canceled" && !pipeline_is_active(db, pipeline_id).await? {
        return Ok(None);
    }
    let now = Some(chrono::Utc::now().naive_utc());
    if !settle_pipeline_if_active(db, pipeline_id, new_status, None, now).await? {
        return Ok(None);
    }
    Ok(Some(new_status.to_string()))
}

/// The tags a job asks for that a runner carrying `runner_labels` does not have.
///
/// The one place the routing rule is spelled. It used to live only inside
/// [`find_pending_job_matching_labels`], which is reachable from the poll route
/// external runners use and from nowhere else — so the in-process runner, which
/// executes jobs without ever asking this question, had no rule to disagree
/// with and simply ran everything (card_4f7703a8b575). A second copy written
/// next to that runner would be a second rule; this is the same one.
///
/// Empty result = the runner may take the job, which includes the untagged job
/// every runner may take. Matching is case-insensitive because the labels are
/// typed by hand at both ends — in a workflow's `runs-on:` and in the operator's
/// `ci.runner_labels`.
pub fn uncovered_job_tags(job_tags: &[String], runner_labels: &[String]) -> Vec<String> {
    let labels_lower: Vec<String> = runner_labels.iter().map(|l| l.to_lowercase()).collect();
    job_tags
        .iter()
        .filter(|tag| !labels_lower.contains(&tag.to_lowercase()))
        .cloned()
        .collect()
}

/// Decode `pipeline_jobs.tags`, the JSON array the column stores.
///
/// `Ok(empty)` for a job that asks for nothing; `Err` for a body that is not a
/// list of strings. The two callers answer a malformed value differently on
/// purpose — the scheduler skips the row, the in-process runner refuses to run
/// it — so this returns the failure rather than choosing for them.
pub fn decode_job_tags(raw: Option<&str>) -> std::result::Result<Vec<String>, serde_json::Error> {
    match raw {
        Some(tags) => serde_json::from_str::<Vec<String>>(tags),
        None => Ok(Vec::new()),
    }
}

/// Find a pending job in one repository that matches the given runner labels.
///
/// A job matches if:
/// - It has no tags (any runner can pick it up)
/// - OR every one of its tags matches one of the runner's labels
///
/// This and every other pick of a pending job comes without the log of its earlier
/// attempts: `log` is `None`, whatever the row has ([`get_job_without_log`]).
pub async fn find_pending_job_matching_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
) -> Result<Option<pipeline_job::Model>> {
    Ok(first_pending_job(db, repo_id, runner_labels, |_| true)
        .await?
        .0)
}

/// What a polling runner may be handed.
#[derive(Debug)]
pub enum PendingPick {
    Job(pipeline_job::Model),
    /// Nothing this runner can run, but a job of steps it would be able to,
    /// were it new enough: the poll says so instead of looking empty.
    NeedsSteps(pipeline_job::Model),
    Nothing,
}

/// [`find_pending_job_matching_labels`] for a runner that may or may not run a
/// job's steps one by one. One that does not is never handed a job of steps —
/// it would run the flat script and drop every step policy.
pub async fn find_pending_job_for_runner(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    runs_steps: bool,
) -> Result<PendingPick> {
    if runs_steps {
        return Ok(
            match find_pending_job_matching_labels(db, repo_id, runner_labels).await? {
                Some(job) => PendingPick::Job(job),
                None => PendingPick::Nothing,
            },
        );
    }
    Ok(
        match first_pending_job(db, repo_id, runner_labels, |job| job.steps.is_none()).await? {
            (Some(job), _) => PendingPick::Job(job),
            (None, Some(stepped)) => PendingPick::NeedsSteps(stepped),
            (None, None) => PendingPick::Nothing,
        },
    )
}

/// The first pending job `runner_labels` cover that `accept` takes, and the
/// first covered one it turned down.
async fn first_pending_job(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    accept: impl FnMut(&pipeline_job::Model) -> bool,
) -> Result<(Option<pipeline_job::Model>, Option<pipeline_job::Model>)> {
    first_runnable(db, repo_id, runner_labels, None, 0, accept).await
}

/// The first job after `after` — one the runner was just found unable to run —
/// that `runner_labels` cover and `accept` takes, in the order of the queue.
/// `accept` is asked only about jobs that could run now.
///
/// Like every pick this is a candidate: the claim decides who gets it. It comes
/// without its log ([`find_pending_job_matching_labels`]).
pub async fn next_pending_job(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    after: i64,
    accept: impl FnMut(&pipeline_job::Model) -> bool,
) -> Result<Option<pipeline_job::Model>> {
    Ok(
        first_runnable(db, repo_id, runner_labels, None, after, accept)
            .await?
            .0,
    )
}

/// [`next_pending_job`] for a runner that runs jobs only in containers: one that
/// names no image is passed over unread, unless it asks for one of `image_labels`,
/// for which the runner has an image.
pub async fn next_pending_container_job(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    image_labels: &[String],
    after: i64,
    accept: impl FnMut(&pipeline_job::Model) -> bool,
) -> Result<Option<pipeline_job::Model>> {
    Ok(first_runnable(
        db,
        repo_id,
        runner_labels,
        Some(image_labels),
        after,
        accept,
    )
    .await?
    .0)
}

/// The jobs [`next_pending_container_job`] passes over although `runner_labels`
/// cover them, of the oldest `limit` without an image.
pub async fn pending_jobs_without_an_image(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    image_labels: &[String],
    limit: u64,
) -> Result<Vec<i64>> {
    let jobs: Vec<QueuedJob> = pending_jobs_page_query(repo_id, Some(false), 0, limit)
        .into_model::<QueuedJob>()
        .all(db)
        .await
        .context("db: find the pending jobs without an image")?;
    Ok(jobs
        .into_iter()
        .filter(|job| labels_cover(job, runner_labels) && !has_an_image(job, image_labels))
        .map(|job| job.id)
        .collect())
}

/// Which of the repository's waiting jobs are agent runs', whether or not their
/// turn has come.
pub async fn pending_agent_jobs(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<std::collections::HashSet<i64>> {
    let jobs: Vec<i64> = pending_agent_jobs_query(repo_id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the pending jobs of agent runs")?;
    Ok(jobs.into_iter().collect())
}

pub(crate) fn pending_agent_jobs_query(repo_id: i64) -> Select<pipeline_job::Entity> {
    pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .join(
            JoinType::InnerJoin,
            pipeline_job::Relation::PipelineStage.def(),
        )
        .join(
            JoinType::InnerJoin,
            pipeline_stage::Relation::Pipeline.def(),
        )
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::RunnerId.is_null())
        .filter(pipeline_job::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::TriggerType.eq(AGENT_RUN_TRIGGER))
}

/// How many jobs a poll reads at first, and how many at most when none of those
/// is for the runner. Nearly every poll ends in the first page.
const FIRST_PAGE: u64 = 50;
const LARGEST_PAGE: u64 = 1000;

/// How many jobs that fit the runner are read whole at a time, past the first.
const WHOLE_JOBS: usize = 100;

/// What a poll reads of a pending job to tell whether it fits the runner. The
/// rest of the row, the script and the steps among it, can be megabytes.
#[derive(Debug, FromQueryResult)]
struct QueuedJob {
    id: i64,
    stage_id: i64,
    image: Option<String>,
    tags: Option<String>,
    matrix_group: Option<String>,
    matrix_max_parallel: Option<i32>,
}

/// The first pending job after `after`, in the order of the queue, that may run
/// now, that `runner_labels` cover and `accept` takes, and the first such one it
/// turned down. With `in_containers` only jobs that name an image are looked at, or
/// that ask for one of these labels.
///
/// The queue is read a page at a time and to its end: a job is not missed
/// because many that are not this runner's stand before it (card_50e3a84d1a54).
async fn first_runnable(
    db: &DatabaseConnection,
    repo_id: i64,
    runner_labels: &[String],
    in_containers: Option<&[String]>,
    mut after: i64,
    mut accept: impl FnMut(&pipeline_job::Model) -> bool,
) -> Result<(Option<pipeline_job::Model>, Option<pipeline_job::Model>)> {
    let mut declined = None;
    let with_image = in_containers
        .is_some_and(<[String]>::is_empty)
        .then_some(true);
    // Whether a matrix with `max-parallel` may give out one more variant.
    let mut has_room = std::collections::HashMap::<(i64, Option<String>), bool>::new();
    let mut whole = 1;
    let mut size = FIRST_PAGE;
    loop {
        let page: Vec<QueuedJob> = pending_jobs_page_query(repo_id, with_image, after, size)
            .into_model::<QueuedJob>()
            .all(db)
            .await
            .context("db: find pending jobs")?;
        let last = page.last().map(|job| job.id);
        let is_full = page.len() as u64 == size;

        let mut fitting = Vec::new();
        for job in page {
            if !labels_cover(&job, runner_labels)
                || in_containers.is_some_and(|labels| !has_an_image(&job, labels))
            {
                continue;
            }
            // A matrix at its `max-parallel` keeps its next variant back; the
            // claim re-checks under the graph lock.
            if let Some(limit) = job.matrix_max_parallel {
                let matrix = (job.stage_id, job.matrix_group);
                let room = match has_room.get(&matrix) {
                    Some(room) => *room,
                    None => {
                        let room = crate::ops::pipeline_matrix_ops::below_max_parallel(
                            db,
                            matrix.0,
                            matrix.1.as_deref(),
                            limit,
                        )
                        .await?;
                        has_room.insert(matrix, room);
                        room
                    }
                };
                if !room {
                    continue;
                }
            }
            fitting.push(job.id);
            if fitting.len() == whole {
                let ids = std::mem::take(&mut fitting);
                if let Some(job) = first_accepted(db, ids, &mut accept, &mut declined).await? {
                    return Ok((Some(job), declined));
                }
                whole = WHOLE_JOBS;
            }
        }
        if let Some(job) = first_accepted(db, fitting, &mut accept, &mut declined).await? {
            return Ok((Some(job), declined));
        }

        match last {
            Some(last) if is_full => after = last,
            _ => return Ok((None, declined)),
        }
        size = Ord::min(size * 4, LARGEST_PAGE);
    }
}

/// Whether `runner_labels` cover what `job` asks of its runner. A job whose tags
/// cannot be read is nobody's.
fn labels_cover(job: &QueuedJob, runner_labels: &[String]) -> bool {
    match decode_job_tags(job.tags.as_deref()) {
        Ok(tags) => uncovered_job_tags(&tags, runner_labels).is_empty(),
        Err(error) => {
            tracing::warn!(
                job_id = job.id,
                error = %error,
                "skipping pending job with malformed runner tags"
            );
            false
        }
    }
}

/// Whether `job` names an image or asks for one of `image_labels`.
fn has_an_image(job: &QueuedJob, image_labels: &[String]) -> bool {
    job.image.is_some()
        || decode_job_tags(job.tags.as_deref()).is_ok_and(|tags| {
            let with_images = |tag: &String| {
                let tag = tag.to_lowercase();
                image_labels.iter().any(|label| label.to_lowercase() == tag)
            };
            tags.iter().any(with_images)
        })
}

/// The first of the jobs `ids` that `accept` takes; the first one it does not
/// goes to `declined`, unless there is one already. A job somebody took since
/// the page was read is passed over. They come without their logs
/// ([`get_job_without_log`]).
async fn first_accepted(
    db: &DatabaseConnection,
    ids: Vec<i64>,
    accept: &mut impl FnMut(&pipeline_job::Model) -> bool,
    declined: &mut Option<pipeline_job::Model>,
) -> Result<Option<pipeline_job::Model>> {
    if ids.is_empty() {
        return Ok(None);
    }
    let jobs = without_log(pipeline_job::Entity::find())
        .filter(pipeline_job::Column::Id.is_in(ids))
        .filter(pipeline_job::Column::Status.eq("pending"))
        .order_by_asc(pipeline_job::Column::Id)
        .all(db)
        .await
        .context("db: read the jobs that fit a runner")?;
    for job in jobs {
        if accept(&job) {
            return Ok(Some(job));
        }
        declined.get_or_insert(job);
    }
    Ok(None)
}

/// Pending, unassigned jobs of one repository that may run now, oldest first:
/// every rule but the runner's own is asked here, so that a page of the queue
/// holds jobs to hand out and not jobs to pass over.
///
/// A stage that waits for a person (`manual`, `waiting_approval`) or was
/// `canceled` holds its jobs back, and so does a pipeline that has left
/// `pending`/`running`; a job of a stage that is not reached yet waits for the
/// ones before it ([`stage_is_reached`]). A pipeline that waits for
/// its concurrency group holds every job back (`pipeline_concurrency_ops`); the
/// claim need not ask again, because a turn that has come is not taken back.
///
/// The `(repo_id, status, id)` index on `pipeline_jobs` gives the engine the
/// repository's pending jobs and nothing else, in the order of the queue;
/// `query_plan_tests` holds it to that.
///
/// A placeholder for a matrix decided at run time is not among them: it is
/// replaced by its variants, never run (see `pipeline_matrix_ops`). Nor is a
/// job held until the jobs it needs have finished: it is released or skipped
/// first (see `pipeline_condition_ops`). A job that joined a concurrency group of
/// its own waits for its turn there as a pipeline does.
pub(crate) fn pending_jobs_query(repo_id: i64) -> Select<pipeline_job::Entity> {
    active_pending_jobs_query(repo_id)
        .filter(pipeline_concurrency_ops::job_has_its_turn())
        .filter(pipeline_job::Column::DeferredMatrix.is_null())
        .filter(pipeline_job::Column::DeferredCondition.is_null())
}

/// The first `size` jobs of [`pending_jobs_query`] after the job `after`, as
/// [`QueuedJob`]; of those with an image or without one, if `with_image` says so.
pub(crate) fn pending_jobs_page_query(
    repo_id: i64,
    with_image: Option<bool>,
    after: i64,
    size: u64,
) -> Select<pipeline_job::Entity> {
    let image = pipeline_job::Column::Image;
    pending_jobs_query(repo_id)
        .select_only()
        .columns([
            pipeline_job::Column::Id,
            pipeline_job::Column::StageId,
            image,
            pipeline_job::Column::Tags,
            pipeline_job::Column::MatrixGroup,
            pipeline_job::Column::MatrixMaxParallel,
        ])
        .filter(pipeline_job::Column::Id.gt(after))
        .apply_if(with_image, |query, with_image| {
            query.filter(if with_image {
                image.is_not_null()
            } else {
                image.is_null()
            })
        })
        .limit(size)
}

/// [`pending_jobs_query`] with the matrix placeholders and held jobs still in
/// it.
pub(crate) fn active_pending_jobs_query(repo_id: i64) -> Select<pipeline_job::Entity> {
    pipeline_job::Entity::find()
        .join(
            JoinType::InnerJoin,
            pipeline_job::Relation::PipelineStage.def(),
        )
        .join(
            JoinType::InnerJoin,
            pipeline_stage::Relation::Pipeline.def(),
        )
        .filter(pipeline_job::Column::Status.eq("pending"))
        // With the bare column SQLite takes the index on `(status, runner_id)` for as
        // good as the one that starts with the repository, and since 3.54 it reads the
        // pending jobs of the whole server by it.
        .filter(Expr::cust("+pipeline_jobs.runner_id IS NULL"))
        .filter(pipeline_job::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::Status.is_in(["pending", "running"]))
        .filter(pipeline_stage::Column::Status.is_not_in([
            "manual",
            "waiting_approval",
            "canceled",
        ]))
        .filter(stage_is_reached())
        .filter(pipeline_concurrency_ops::has_its_turn())
        .order_by_asc(pipeline_job::Column::Id)
}

/// The condition, on a row of `pipeline_jobs` beside its `pipeline_stages` row,
/// that the job's stage is reached: every stage that comes before it in its
/// pipeline succeeded — or, for a job that runs after a failure
/// ([`RUNS_AFTER_FAILURE_WHEN`]), every one of them has finished, whatever its
/// outcome.
fn stage_is_reached() -> SimpleExpr {
    let earlier = Alias::new("earlier_stage");
    let status = || Expr::col((earlier.clone(), pipeline_stage::Column::Status));
    let mut unfinished = sea_query::Query::select();
    unfinished
        .column((earlier.clone(), pipeline_stage::Column::Id))
        .from_as(pipeline_stage::Entity, earlier.clone())
        .and_where(
            Expr::col((earlier.clone(), pipeline_stage::Column::PipelineId))
                .equals((pipeline_stage::Entity, pipeline_stage::Column::PipelineId)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline_stage::Column::StageOrder)).lt(Expr::col((
                pipeline_stage::Entity,
                pipeline_stage::Column::StageOrder,
            ))),
        )
        .and_where(status().ne("success"))
        .and_where(
            pipeline_job::Column::WhenCondition
                .ne(RUNS_AFTER_FAILURE_WHEN)
                .or(status().is_in(ACTIVE_WORK_STATUSES)),
        );
    Expr::exists(unfinished).not()
}

#[cfg(test)]
mod job_tag_matching_tests {
    use super::*;
    use sea_orm::{ConnectOptions, Database};

    async fn setup_with_job(tags: Option<&str>) -> (DatabaseConnection, i64) {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect to in-memory db");
        crate::run_migrations(&db).await.expect("run migrations");
        for statement in [
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'ci-tags', 'ci-tags@test.com', 'x', 0, 1, '2024-01-01', '2024-01-01')",
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'ci-tags', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')",
        ] {
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                statement,
            ))
            .await
            .expect("seed row");
        }
        let pipeline = create_pipeline(
            &db,
            1,
            "1111111111111111111111111111111111111111",
            "refs/heads/main",
            "push",
            None,
        )
        .await
        .expect("create pipeline");
        let stage = create_stage(&db, pipeline.id, "test", 0)
            .await
            .expect("create stage");
        let job = create_job(
            &db,
            stage.id,
            "deploy",
            "echo deploy",
            None,
            tags,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create job");
        (db, job.id)
    }

    /// The scheduling gates the poll applies besides labels: a stage waiting
    /// for a person, a canceled stage, an unfinished earlier stage and a
    /// pipeline that left `pending`/`running` each hold a pending job back.
    /// The poll moved these checks from per-job Rust into its query
    /// (card_6eba06ebef97); nothing else held them before this test.
    #[tokio::test]
    async fn only_jobs_whose_stage_and_pipeline_may_run_are_handed_out() {
        let (db, first_job) = setup_with_job(None).await;
        let first = get_job(&db, first_job)
            .await
            .expect("load first job")
            .expect("first job exists");
        let first_stage = get_stage_by_id(&db, first.stage_id)
            .await
            .expect("load first stage")
            .expect("first stage exists");
        let pipeline_id = first_stage.pipeline_id;
        let later_stage = create_stage(&db, pipeline_id, "deploy", 1)
            .await
            .expect("create later stage");
        let later_job = create_job(
            &db,
            later_stage.id,
            "ship",
            "echo ship",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create later job")
        .id;

        let set_job = |id: i64, status: &'static str| {
            let db = &db;
            async move {
                db.execute_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("UPDATE pipeline_jobs SET status = '{status}' WHERE id = {id}"),
                ))
                .await
                .expect("set job status");
            }
        };
        let handed_out = || async {
            find_pending_job_matching_labels(&db, 1, &[])
                .await
                .expect("poll for work")
                .map(|job| job.id)
        };

        assert_eq!(
            handed_out().await,
            Some(first_job),
            "oldest runnable job first"
        );

        set_job(first_job, "running").await;
        assert_eq!(
            handed_out().await,
            None,
            "a later stage's job was handed out while the earlier stage runs"
        );
        set_job(first_job, "pending").await;

        for held in ["manual", "waiting_approval", "canceled"] {
            update_stage_status(&db, first_stage.id, held, None, None)
                .await
                .expect("hold the first stage");
            assert_eq!(
                handed_out().await,
                None,
                "a job was handed out from, or after, a `{held}` stage"
            );
        }

        set_job(first_job, "success").await;
        update_stage_status(&db, first_stage.id, "success", None, None)
            .await
            .expect("finish the first stage");
        assert_eq!(
            handed_out().await,
            Some(later_job),
            "the later stage's job was held after the earlier stage succeeded"
        );

        update_pipeline_status(&db, pipeline_id, "failed", None, None)
            .await
            .expect("fail the pipeline");
        assert_eq!(
            handed_out().await,
            None,
            "a job was handed out from a pipeline that is no longer running"
        );
    }

    /// card_201c1acaec2e: past a job a runner cannot run, the next one it can
    /// is found in the order of the queue, by the same rules as the first,
    /// however many are in between (card_50e3a84d1a54).
    #[tokio::test]
    async fn the_next_job_is_looked_for_in_order_to_the_end_of_the_queue() {
        let (db, first) = setup_with_job(None).await;
        let stage_id = get_job(&db, first).await.unwrap().unwrap().stage_id;
        let add = |name: String, tags: Option<&'static str>| {
            let db = &db;
            async move {
                create_job(
                    db, stage_id, &name, "echo", None, tags, None, None, None, None, false, None,
                    None, None,
                )
                .await
                .expect("create job")
                .id
            }
        };
        let tagged = add("tagged".into(), Some(r#"["gpu"]"#)).await;
        let mut old = Vec::new();
        for index in 0..260 {
            old.push(add(format!("new-only-{index}"), None).await);
        }
        let within = add("within".into(), None).await;
        let beyond = add("beyond".into(), None).await;

        let next = |after: i64, refused: Vec<i64>| {
            let db = &db;
            async move {
                let mut asked = Vec::new();
                let job = next_pending_job(db, 1, &[], after, |job| {
                    asked.push(job.id);
                    !refused.contains(&job.id)
                })
                .await
                .expect("look past a job")
                .map(|job| job.id);
                (job, asked)
            }
        };

        let (job, asked) = next(first, Vec::new()).await;
        assert_eq!(job, Some(old[0]), "the oldest one behind it");
        assert!(!asked.contains(&tagged), "its labels are not the runner's");

        let (job, asked) = next(first, old.clone()).await;
        assert_eq!(job, Some(within));
        assert_eq!(asked.len(), old.len() + 1);

        let mut refused = old.clone();
        refused.push(within);
        let (job, _) = next(first, refused.clone()).await;
        assert_eq!(job, Some(beyond));
        refused.push(beyond);
        assert_eq!(next(first, refused).await.0, None);
        assert_eq!(next(within, Vec::new()).await.0, Some(beyond));

        let other_repository = next_pending_job(&db, 2, &[], first, |_| true)
            .await
            .expect("look in another repository");
        assert!(other_repository.is_none());
    }

    /// `count` more rows like row `like` of `table`, as rows 1001, 1002 and on.
    /// `changed` gives a column another value; `n.i` in it is the row's number,
    /// from 1.
    async fn copies(
        db: &DatabaseConnection,
        table: &str,
        like: i64,
        count: usize,
        changed: &[(&str, &str)],
    ) {
        let columns: Vec<String> = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!("SELECT name FROM pragma_table_info('{table}')"),
            ))
            .await
            .expect("list columns")
            .iter()
            .map(|row| row.try_get("", "name").expect("column name"))
            .collect();
        let values: Vec<String> = columns
            .iter()
            .map(|column| {
                let changed = changed.iter().find(|(name, _)| name == column);
                match changed {
                    Some((_, value)) => (*value).to_owned(),
                    None if column == "id" => "1000 + n.i".to_string(),
                    None => format!("source.\"{column}\""),
                }
            })
            .collect();
        let columns: Vec<String> = columns.iter().map(|name| format!("\"{name}\"")).collect();
        db.execute_unprepared(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count}) \
             INSERT INTO {table} ({}) SELECT {} FROM {table} AS source, n WHERE source.id = {like}",
            columns.join(", "),
            values.join(", "),
        ))
        .await
        .expect("copy a row");
    }

    /// The statements `db` sends from now on.
    fn sent_by(db: &mut DatabaseConnection) -> std::sync::Arc<std::sync::Mutex<Vec<Statement>>> {
        let sent = std::sync::Arc::<std::sync::Mutex<Vec<Statement>>>::default();
        let sink = std::sync::Arc::clone(&sent);
        db.set_metric_callback(move |info| sink.lock().unwrap().push(info.statement.clone()));
        sent
    }

    /// card_50e3a84d1a54: a poll names no list of the whole backlog to the
    /// database — past 65 535 stages PostgreSQL refused it, and every runner of
    /// the repository got a `500` — and yet finds the one job behind it.
    #[tokio::test]
    async fn a_poll_reads_a_long_backlog_in_parts_and_to_its_end() {
        const BACKLOG: usize = 2500;
        let (mut db, first) = setup_with_job(Some(r#"["gpu"]"#)).await;
        let stage = get_job(&db, first).await.unwrap().unwrap().stage_id;
        let pipeline = get_stage_by_id(&db, stage)
            .await
            .unwrap()
            .unwrap()
            .pipeline_id;
        copies(&db, "pipelines", pipeline, BACKLOG, &[]).await;
        let own = ("pipeline_id", "1000 + n.i");
        copies(&db, "pipeline_stages", stage, BACKLOG, &[own]).await;
        let last = format!("CASE WHEN n.i = {BACKLOG} THEN NULL ELSE source.tags END");
        let own = ("stage_id", "1000 + n.i");
        copies(
            &db,
            "pipeline_jobs",
            first,
            BACKLOG,
            &[own, ("tags", &last)],
        )
        .await;
        let sent = sent_by(&mut db);

        let found = find_pending_job_matching_labels(&db, 1, &[])
            .await
            .expect("poll for work")
            .map(|job| job.id);
        assert_eq!(found, Some(1000 + BACKLOG as i64));

        // The same jobs, held for what they need.
        db.execute_unprepared("UPDATE pipeline_jobs SET deferred_condition = '{}'")
            .await
            .expect("hold the jobs");
        // Before one of them a stage has not finished.
        db.execute_unprepared(&format!(
            "INSERT INTO pipeline_stages (pipeline_id, name, stage_order, status) \
             VALUES ({pipeline}, 'before', -1, 'running')"
        ))
        .await
        .expect("put a stage before the first");
        let held = crate::ops::pipeline_condition_ops::ready_deferred_conditions(&db, 1)
            .await
            .expect("look for held jobs");
        assert_eq!(held.len(), BACKLOG);
        assert!(held.iter().all(|job| job.id != first));

        for statement in sent.lock().unwrap().iter() {
            let bound = statement.values.as_ref().map_or(0, |values| values.0.len());
            assert!(bound <= 200, "{bound} values in {}", statement.sql);
        }
    }

    /// A matrix at its `max-parallel` is counted once for a poll, not once for
    /// every variant that waits.
    #[tokio::test]
    async fn a_full_matrix_is_counted_once_and_what_follows_it_runs() {
        let (mut db, first) = setup_with_job(None).await;
        let stage = get_job(&db, first).await.unwrap().unwrap().stage_id;
        crate::ops::pipeline_matrix_ops::set_matrix_membership(&db, first, "m", false, Some(1))
            .await
            .expect("make it a variant");
        copies(&db, "pipeline_jobs", first, 300, &[]).await;
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET status = 'running' WHERE id = {first}"
        ))
        .await
        .expect("run the first variant");
        let after = create_job(
            &db, stage, "after", "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create the job behind the matrix");
        let sent = sent_by(&mut db);

        let found = find_pending_job_matching_labels(&db, 1, &[])
            .await
            .expect("poll for work")
            .map(|job| job.id);
        assert_eq!(found, Some(after.id));
        let counts = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|statement| statement.sql.contains("COUNT("))
            .count();
        assert_eq!(counts, 1, "one matrix");
    }

    #[tokio::test]
    async fn an_unlabelled_runner_cannot_take_a_tagged_job() {
        let (db, job_id) = setup_with_job(Some(r#"["prod-deploy"]"#)).await;

        let matched = find_pending_job_matching_labels(&db, 1, &[])
            .await
            .expect("look for work for an unlabelled runner");

        assert!(
            matched.is_none(),
            "an empty runner label set must not erase a job's tag requirement"
        );
        let persisted = get_job(&db, job_id)
            .await
            .expect("reload tagged job")
            .expect("tagged job still exists");
        assert_eq!(persisted.status, "pending");
        assert_eq!(persisted.runner_id, None);
    }

    #[tokio::test]
    async fn one_matching_label_does_not_satisfy_all_job_tags() {
        let (db, job_id) = setup_with_job(Some(r#"["linux","prod-deploy"]"#)).await;

        let matched = find_pending_job_matching_labels(&db, 1, &["linux".to_string()])
            .await
            .expect("look for work with only one required label");

        assert!(
            matched.is_none(),
            "one shared label must not erase the job's remaining tag requirements"
        );
        let persisted = get_job(&db, job_id)
            .await
            .expect("reload multiply-tagged job")
            .expect("multiply-tagged job still exists");
        assert_eq!(persisted.status, "pending");
        assert_eq!(persisted.runner_id, None);
    }

    #[tokio::test]
    async fn a_runner_carrying_all_required_labels_can_take_the_tagged_job() {
        let (db, job_id) = setup_with_job(Some(r#"["linux","PROD-DEPLOY"]"#)).await;

        let matched = find_pending_job_matching_labels(
            &db,
            1,
            &["prod-deploy".to_string(), "LINUX".to_string()],
        )
        .await
        .expect("look for matching tagged work")
        .expect("every required label matches regardless of case or order");

        assert_eq!(matched.id, job_id);
    }

    #[tokio::test]
    async fn a_comma_bearing_tag_matches_one_structural_runner_label() {
        let (db, job_id) = setup_with_job(Some(r#"["gpu,a100"]"#)).await;

        let runner_labels = ["gpu,a100".to_string()];
        assert!(uncovered_job_tags(&["gpu,a100".to_string()], &runner_labels).is_empty());

        let matched = find_pending_job_matching_labels(&db, 1, &runner_labels)
            .await
            .expect("look for a job whose tag contains a comma")
            .expect("the comma is label content, not a list delimiter");

        assert_eq!(matched.id, job_id);
    }

    #[tokio::test]
    async fn an_unlabelled_runner_can_still_take_an_untagged_job() {
        for tags in [None, Some("[]")] {
            let (db, job_id) = setup_with_job(tags).await;

            let matched = find_pending_job_matching_labels(&db, 1, &[])
                .await
                .expect("look for untagged work")
                .expect("an untagged job remains eligible");

            assert_eq!(matched.id, job_id);
        }
    }
}

/// When every job at work was last heard of, `assigned` or `running`, with its
/// attempt.
pub async fn last_words_of_jobs(
    db: &DatabaseConnection,
) -> Result<Vec<(i64, (i64, chrono::NaiveDateTime))>> {
    let words: Vec<(i64, i64, chrono::NaiveDateTime)> = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .column(pipeline_job::Column::Attempt)
        .column(pipeline_job::Column::UpdatedAt)
        .filter(pipeline_job::Column::Status.is_in(["assigned", "running"]))
        .filter(pipeline_job::Column::UpdatedAt.is_not_null())
        .into_tuple()
        .all(db)
        .await
        .context("db: read when the jobs at work were last heard of")?;
    Ok(words
        .into_iter()
        .map(|(id, attempt, at)| (id, (attempt, at)))
        .collect())
}

/// Pipelines that were still unfinished when a *previous* process stopped.
///
/// `created_before` is the instant this process started, and that is the whole
/// safety argument: the embedded runner lives in memory, so a pipeline created
/// before this process existed has no executor in it — nothing here can collide
/// with a run that is actually in flight. A wall-clock grace ("older than 30
/// seconds") would not give that: a slow startup could reach a pipeline this
/// process had just begun, and two runners on one pipeline execute the same
/// job twice.
///
/// Only `pending` / `running` are leftovers. `manual` and `waiting_approval`
/// are pipelines waiting for a *person*, which a restart does not interrupt —
/// resuming those would be answering a question nobody asked.
pub async fn find_interrupted_pipelines(
    db: &DatabaseConnection,
    created_before: chrono::NaiveDateTime,
) -> Result<Vec<pipeline::Model>> {
    pipeline::Entity::find()
        .filter(pipeline::Column::Status.is_in(RUNNABLE_PIPELINE_STATUSES))
        .filter(pipeline::Column::CreatedAt.lte(created_before))
        .order_by_asc(pipeline::Column::Id)
        .all(db)
        .await
        .context("db: find interrupted pipelines")
}

/// Refresh watchdog liveness for one job while it is still executing.
///
/// The status filter is intentional: a late heartbeat must not make a
/// canceled or otherwise settled job look active again. Returns whether the
/// job was still running and therefore touched.
pub async fn touch_running_job(db: &impl ConnectionTrait, job_id: i64) -> Result<bool> {
    let result = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .filter(pipeline_job::Column::Status.eq("running"))
        .col_expr(
            pipeline_job::Column::UpdatedAt,
            Expr::value(chrono::Utc::now().naive_utc()),
        )
        .exec(db)
        .await
        .context("db: touch running job")?;
    Ok(result.rows_affected == 1)
}

/// Refresh the running jobs of a runner that just heartbeated: the ones it
/// holds, as `(id, attempt)`, and no other. They are locked by id, whatever
/// order the runner names them in ([`lock_pipeline_for_transition`]).
///
/// `assigned` is deliberately excluded: a live runner that accepted work but
/// never started it must still hit the watchdog's assignment deadline.
pub async fn touch_held_jobs(
    db: &impl ConnectionTrait,
    runner_id: i64,
    held: &[(i64, Option<i64>)],
) -> Result<()> {
    let mut held = held.to_vec();
    held.sort_unstable();
    for (job_id, attempt) in &held {
        let mut touch = pipeline_job::Entity::update_many()
            .filter(pipeline_job::Column::Id.eq(*job_id))
            .filter(pipeline_job::Column::RunnerId.eq(Some(runner_id)))
            .filter(pipeline_job::Column::Status.eq("running"))
            .col_expr(
                pipeline_job::Column::UpdatedAt,
                Expr::value(chrono::Utc::now().naive_utc()),
            );
        if let Some(attempt) = attempt {
            touch = touch.filter(pipeline_job::Column::Attempt.eq(*attempt));
        }
        touch.exec(db).await.context("db: touch held job")?;
    }
    Ok(())
}

/// The unfinished jobs a runner was given, `silent_since` narrowing them to
/// those nothing has been heard of since then. They come without their logs: `log`
/// is `None`, whatever the row has ([`get_job_without_log`]).
pub async fn open_jobs_of_runner(
    db: &impl ConnectionTrait,
    runner_id: i64,
    silent_since: Option<chrono::NaiveDateTime>,
) -> Result<Vec<pipeline_job::Model>> {
    let mut open = without_log(pipeline_job::Entity::find())
        .filter(pipeline_job::Column::RunnerId.eq(Some(runner_id)))
        .filter(pipeline_job::Column::Status.is_in(["assigned", "running"]))
        .order_by_asc(pipeline_job::Column::Id);
    if let Some(silent_since) = silent_since {
        open = open.filter(pipeline_job::Column::UpdatedAt.lte(silent_since));
    }
    open.all(db)
        .await
        .context("db: list the jobs a runner holds")
}

/// The trigger an agent run's pipeline carries (`rg_core::ci::AGENT_RUN_EVENT`).
pub const AGENT_RUN_TRIGGER: &str = "agent_run";

/// What the log of an agent run's job says when its executor was lost.
pub const AGENT_JOB_LOST_NOTICE: &str = "[plombir-git] This agent run was stopped: the runner \
executing it was lost or stopped. An agent is not restarted halfway through its work; assign \
the issue to the bot again for a new run.";

/// Fail `job`, in `tx`, with its pipeline, if it is an agent run's, instead of
/// handing it back to the queue. `None` for any other job, and nothing is written
/// of that one. The caller owes what the transition says as after any finish.
/// It says that the job was not settled when the pipeline was over already: that
/// end is somebody else's, and nothing was written here either.
///
/// Every path that hands work back — a runner lost or stopped, a job stuck,
/// an embedded runner shutting down — goes through here, because for an
/// agent run "again" is not "the same": the attempt already holds a token,
/// may have pushed half its work and opened its pull request, and a second
/// runner starting it from the top would do it all again beside what is
/// there (card_4e61d764c20c). The run ends instead, and the next agent run
/// pass (`rg_core::agent::run`) ends it as `failed` and deletes its token.
/// The live log is kept, with [`AGENT_JOB_LOST_NOTICE`] after it.
async fn fail_agent_run_job<C: ConnectionTrait + TransactionTrait>(
    tx: &C,
    job: &pipeline_job::Model,
) -> Result<Option<FinishRunnerJobTransition>> {
    let Some(stage) = get_stage_by_id(tx, job.stage_id).await? else {
        return Ok(None);
    };
    let Some(pipeline) = get_pipeline(tx, stage.pipeline_id).await? else {
        return Ok(None);
    };
    if pipeline.trigger_type != AGENT_RUN_TRIGGER {
        return Ok(None);
    }
    // The pipeline before the job whose log is written, and as it is now:
    // one that ended in the meantime was not stopped here.
    let pipeline = lock_pipeline_for_transition(tx, pipeline.id, "a lost agent job").await?;
    if !is_active_pipeline_work(&pipeline.status) {
        return Ok(Some(FinishRunnerJobTransition::default()));
    }
    append_job_log_text(tx, job.id, AGENT_JOB_LOST_NOTICE).await?;
    settle_pipeline_chain_in_transaction(tx, pipeline.id, "failed", None).await?;
    Ok(Some(FinishRunnerJobTransition {
        job_settled: true,
        job_completed_now: true,
        completed_pipeline: get_pipeline(tx, pipeline.id).await?,
        pipeline_completed_now: true,
    }))
}

/// The pipeline of job `job_id`, to name in a condition.
pub(crate) fn pipeline_id_of_job(job_id: i64) -> SelectStatement {
    let stage = Query::select()
        .column(pipeline_job::Column::StageId)
        .from(pipeline_job::Entity)
        .and_where(pipeline_job::Column::Id.eq(job_id))
        .to_owned();
    Query::select()
        .column(pipeline_stage::Column::PipelineId)
        .from(pipeline_stage::Entity)
        .and_where(pipeline_stage::Column::Id.in_subquery(stage))
        .to_owned()
}

/// The pipeline of job `job_id` when it is an agent run's; what [`requeue_job`]
/// locks before the job.
async fn agent_pipeline_of_job(db: &impl ConnectionTrait, job_id: i64) -> Result<Option<i64>> {
    pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::TriggerType.eq(AGENT_RUN_TRIGGER))
        .filter(pipeline::Column::Id.in_subquery(pipeline_id_of_job(job_id)))
        .into_tuple()
        .one(db)
        .await
        .context("db: look for the agent run's pipeline a job is of")
}

/// How many bytes of the job's log the step logs of one interrupted attempt may
/// take: what one attempt may print altogether (`rg_process::MAX_JOB_LOG_BYTES`).
const STEP_LOGS_KEPT_PER_ATTEMPT: usize = 2 * 1024 * 1024;

/// How many bytes the log of all interrupted attempts together may take, with
/// every heading in it. A job a crashing server keeps starting over must not
/// fill the database with it.
const LOG_KEPT_OF_ALL_ATTEMPTS: usize = 8 * 1024 * 1024;

/// The end of a kept log that reached its limit. Nothing is kept after it.
const LOG_LIMIT_NOTICE: &str =
    "\n[plombir-git] The log of this job's interrupted attempts is at its limit of 8 MiB. The \
     rest of it is left out, and so is the log of every later attempt that is interrupted.\n";

/// How much is kept before [`LOG_LIMIT_NOTICE`]: the room for the notice is
/// never given to anything else. So a kept log longer than this ends with it.
const LOG_KEPT_BEFORE_NOTICE: usize = LOG_KEPT_OF_ALL_ATTEMPTS - LOG_LIMIT_NOTICE.len();

/// What became of a job that was to go back to the queue.
#[derive(Debug)]
#[must_use = "the end of an agent run's job has to be followed up"]
pub enum HandBack {
    Queued,
    /// It is an agent run's, which has failed with it ([`fail_agent_run_job`]).
    Ended(Box<EndedJob>),
    /// It was no longer what the caller had read, or an agent run's whose pipeline
    /// was over already. Nothing was written.
    Left,
}

impl HandBack {
    pub fn is_queued(&self) -> bool {
        matches!(self, Self::Queued)
    }
}

/// Put an `assigned` or `running` job that is still what `held` says back in
/// the queue, with no runner.
///
/// The next attempt runs on the same row, and it replaces the log and starts
/// the steps over. So what this attempt left moves out of its way first, in
/// the same transaction: the job's log stays where it is, the logs of the
/// steps it does not show whole follow, then a line that says the attempt was interrupted, and all of
/// it lies before `log_kept` from then on. The heading comes after the text
/// and not above it, because a page that follows the log reads on from an
/// offset, and nothing it has read may move.
///
/// A job of an agent run is failed instead ([`fail_agent_run_job`]). That ends
/// its pipeline, which `agent_pipeline`
/// ([`agent_pipeline_of_job`]) names, so that it is locked before the job
/// ([`lock_pipeline_for_transition`]).
async fn requeue_job<C: ConnectionTrait + TransactionTrait>(
    tx: &C,
    job_id: i64,
    agent_pipeline: Option<i64>,
    held: Condition,
) -> Result<HandBack> {
    if let Some(pipeline_id) = agent_pipeline {
        lock_pipeline_for_transition(tx, pipeline_id, "agent job hand-back").await?;
    }
    // The first statement writes: it takes the row's lock, and on SQLite the
    // write lock before anything was read.
    let locked = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .filter(pipeline_job::Column::Status.is_in(["assigned", "running"]))
        .filter(held)
        .col_expr(
            pipeline_job::Column::LogLength,
            Expr::col(pipeline_job::Column::LogLength).add(1),
        )
        .exec(tx)
        .await
        .context("db: lock the job to hand back")?;
    if locked.rows_affected != 1 {
        return Ok(HandBack::Left);
    }
    let mut job = get_job(tx, job_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("job {job_id} disappeared while it was handed back"))?;
    job.log_length -= 1;
    set_job_log_length(tx, job_id, job.log_length).await?;
    if let Some(transition) = fail_agent_run_job(tx, &job).await? {
        return Ok(if transition.job_settled {
            HandBack::Ended(Box::new(EndedJob { job, transition }))
        } else {
            HandBack::Left
        });
    }
    if job.status == "running" {
        keep_attempt_log(tx, &job).await?;
    }
    // `reset_job_steps` also expires any live artifacts from this interrupted
    // attempt in the same transaction.
    super::pipeline_step_ops::reset_job_steps(tx, job_id).await?;
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::Status, Expr::value("pending"))
        .col_expr(
            pipeline_job::Column::RunnerId,
            Expr::value(sea_orm::Value::BigInt(None)),
        )
        .col_expr(
            pipeline_job::Column::MaskSecretsEncrypted,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pipeline_job::Column::UpdatedAt,
            Expr::value(chrono::Utc::now().naive_utc()),
        )
        .exec(tx)
        .await
        .context("db: hand the job back to the queue")?;
    Ok(HandBack::Queued)
}

async fn set_job_log_length(db: &impl ConnectionTrait, job_id: i64, length: i64) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::LogLength, Expr::value(length))
        .exec(db)
        .await
        .context("db: write job log length")?;
    Ok(())
}

/// Close the log of the attempt `job` was on; see [`requeue_job`]. An attempt
/// that printed nothing leaves nothing, and neither does one whose job has a
/// kept log at its limit.
///
/// `job` is the whole row, as [`get_job`] reads it: of one read without its log, what
/// the first attempt printed would be lost.
async fn keep_attempt_log(db: &impl ConnectionTrait, job: &pipeline_job::Model) -> Result<()> {
    let steps = pipeline_job_step::Entity::find()
        .filter(pipeline_job_step::Column::JobId.eq(job.id))
        .filter(pipeline_job_step::Column::Log.is_not_null())
        .order_by_asc(pipeline_job_step::Column::Number)
        .all(db)
        .await
        .context("db: read the step logs of an interrupted attempt")?;
    if job.log_length <= job.log_kept && steps.is_empty() {
        return Ok(());
    }
    let kept_before = usize::try_from(job.log_kept_bytes)?;
    if kept_before > LOG_KEPT_BEFORE_NOTICE {
        return replace_attempt_log(db, job.id, "").await;
    }
    let room = LOG_KEPT_BEFORE_NOTICE - kept_before;

    let mut text = own_log_of_attempt(db, job, room).await?;
    let own = text.len();
    if job.log_length > 0 {
        text.push('\n');
    }
    let attempt = Ord::max(job.attempt, 1);
    let mut room_for_steps = STEP_LOGS_KEPT_PER_ATTEMPT;
    let own_lines = text.clone();
    let mut shown = ShownLines::of(&own_lines);
    for step in &steps {
        let log = step.log.as_deref().unwrap_or_default();
        if log.is_empty() || shown.take(log) {
            continue;
        }
        // A step says why it failed at its end.
        let mut cut = log.len().saturating_sub(room_for_steps);
        while !log.is_char_boundary(cut) {
            cut += 1;
        }
        let log_end = &log[cut..];
        room_for_steps -= log_end.len();
        text.push_str(&format!(
            "[plombir-git] Attempt {attempt}, step {} ({}), {}{}:\n",
            step.number,
            step.name,
            step.status,
            if cut > 0 { ", the end of its log" } else { "" },
        ));
        text.push_str(log_end);
        if !log_end.is_empty() && !log_end.ends_with('\n') {
            text.push('\n');
        }
    }
    text.push_str(&format!(
        "[plombir-git] Attempt {attempt} was interrupted; the job runs again from the start.\n"
    ));

    let mut end_of_text = text.len();
    if end_of_text > room {
        end_of_text = room;
        while !text.is_char_boundary(end_of_text) {
            end_of_text -= 1;
        }
        text.truncate(end_of_text);
        text.push_str(LOG_LIMIT_NOTICE);
    }
    let end = if end_of_text >= own {
        // All the attempt has logged itself stays where it is stored.
        write_log_chunks(db, job.id, job.log_length, &text[own..]).await?
    } else {
        replace_attempt_log(db, job.id, &text).await?;
        job.log_kept + i64::try_from(text.chars().count())?
    };
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job.id))
        .col_expr(pipeline_job::Column::LogLength, Expr::value(end))
        .col_expr(pipeline_job::Column::LogKept, Expr::value(end))
        .col_expr(
            pipeline_job::Column::LogKeptBytes,
            Expr::value(i64::try_from(kept_before + text.len())?),
        )
        .exec(db)
        .await
        .context("db: keep the log of an interrupted attempt")?;
    Ok(())
}

/// Whether waiting `job` may have the log of an attempt that nobody closed.
fn may_have_an_open_log(job: &pipeline_job::Model) -> bool {
    job.status == "pending" && job.attempt > 0 && job.log_kept == 0 && job.started_at.is_some()
}

/// Close what an interrupted attempt of a waiting job left in its log, before the
/// job is handed out: the attempt that comes next replaces everything after
/// `log_kept` when it ends.
///
/// [`requeue_job`] does so as it hands a job back. A server of v0.4.6 or older
/// handed it back without, and left the text to be lost (card_82a14157d5d7). A
/// job that has not started yet has only notes on why it waits, and those are to
/// be replaced.
pub async fn keep_log_of_a_lost_attempt(db: &DatabaseConnection, job_id: i64) -> Result<()> {
    match get_job_without_log(db, job_id).await? {
        Some(job) if may_have_an_open_log(&job) => {}
        _ => return Ok(()),
    }
    crate::contention::retry_transaction("keep the log of a lost attempt", || async {
        let tx = db.begin().await.context("db: begin keeping a job's log")?;
        let kept = async {
            // Writes first, as `requeue_job` does.
            let locked = pipeline_job::Entity::update_many()
                .filter(pipeline_job::Column::Id.eq(job_id))
                .filter(pipeline_job::Column::Status.eq("pending"))
                .col_expr(
                    pipeline_job::Column::LogLength,
                    Expr::col(pipeline_job::Column::LogLength).add(1),
                )
                .exec(&tx)
                .await
                .context("db: lock the job whose log is kept")?;
            if locked.rows_affected != 1 {
                return Ok(());
            }
            let mut job = get_job(&tx, job_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("job {job_id} disappeared under its lock"))?;
            job.log_length -= 1;
            set_job_log_length(&tx, job_id, job.log_length).await?;
            // Another server may have closed it since.
            if may_have_an_open_log(&job) {
                keep_attempt_log(&tx, &job).await?;
                super::pipeline_step_ops::reset_job_steps(&tx, job_id).await?;
            }
            Ok(())
        }
        .await;
        match kept {
            Ok(()) => tx.commit().await.context("db: commit a job's kept log"),
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(job_id, error = %format!("{rollback:#}"), "keeping a job's log could not be rolled back");
                }
                Err(error)
            }
        }
    })
    .await
}

/// The lines of a job's live log, to tell which of its steps it shows whole.
///
/// By line and not as one text: the live log has the two streams of a step in
/// the order they came, the step's own log has one after the other.
struct ShownLines<'a>(std::collections::HashMap<&'a str, usize>);

impl<'a> ShownLines<'a> {
    fn of(live: &'a str) -> Self {
        let mut lines = std::collections::HashMap::new();
        for line in live.lines() {
            *lines.entry(line).or_default() += 1;
        }
        Self(lines)
    }

    /// Whether every line of `log` is there. If so they are taken: another step
    /// that printed the same is not shown by them.
    fn take(&mut self, log: &str) -> bool {
        let mut needed = std::collections::HashMap::<&str, usize>::new();
        for line in log.lines().filter(|line| !line.is_empty()) {
            *needed.entry(line).or_default() += 1;
        }
        let all = needed
            .iter()
            .all(|(line, count)| self.0.get(line).is_some_and(|left| left >= count));
        if all {
            for (line, count) in needed {
                if let Some(left) = self.0.get_mut(line) {
                    *left -= count;
                }
            }
        }
        all
    }
}

/// What the attempt `job` is on has put into the job's log so far: all of it, or
/// more than `enough` bytes of it. `job` is the whole row, as for [`keep_attempt_log`].
async fn own_log_of_attempt(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    enough: usize,
) -> Result<String> {
    // Only the first attempt has something in the column.
    let mut text = match &job.log {
        Some(log) if job.log_kept == 0 => log.clone(),
        _ => String::new(),
    };
    // A character is a byte at least, so what begins this far is not needed.
    let enough = job.log_kept.saturating_add(i64::try_from(enough)?);
    let chunks = job_log_chunk::Entity::find()
        .filter(job_log_chunk::Column::JobId.eq(job.id))
        .filter(job_log_chunk::Column::StartOffset.gte(job.log_kept))
        .filter(job_log_chunk::Column::StartOffset.lte(enough))
        .order_by_asc(job_log_chunk::Column::StartOffset)
        .all(db)
        .await
        .context("db: read the log of an interrupted attempt")?;
    for chunk in chunks {
        text.push_str(&chunk.content);
    }
    Ok(text)
}

/// [`requeue_job`] in a transaction of its own.
async fn requeue_job_alone(
    db: &DatabaseConnection,
    job_id: i64,
    held: Condition,
) -> Result<HandBack> {
    crate::contention::retry_transaction("hand a job back to the queue", || async {
        // Read ahead of the transaction, whose first statement writes.
        let agent_pipeline = agent_pipeline_of_job(db, job_id).await?;
        let tx = db.begin().await.context("db: begin job hand-back")?;
        match requeue_job(&tx, job_id, agent_pipeline, held.clone()).await {
            Ok(handed_back) => {
                tx.commit().await.context("db: commit job hand-back")?;
                Ok(handed_back)
            }
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(job_id, error = %format!("{rollback:#}"), "a job hand-back could not be rolled back");
                }
                Err(error)
            }
        }
    })
    .await
}

/// Reset a stuck job back to pending, unassigning the runner. A job of an
/// agent run is failed instead ([`fail_agent_run_job`]).
///
/// `job` is the row the watchdog judged it by. One that has settled, was handed
/// out anew or said something since is left as it is.
pub async fn reset_stuck_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
) -> Result<HandBack> {
    let unheard_of = Condition::all()
        .add(pipeline_job::Column::Attempt.eq(job.attempt))
        .add(match job.updated_at {
            Some(last_word) => pipeline_job::Column::UpdatedAt.eq(last_word),
            None => pipeline_job::Column::UpdatedAt.is_null(),
        });
    requeue_job_alone(db, job.id, unheard_of).await
}

/// Hand one still-active job back to the pool, unassigning its runner.
///
/// For an executor that has a job id but no `runners` row to key on — the
/// embedded runner, which is not registered anywhere and so cannot be swept by
/// runner id (card_34368880dc20).
///
/// It races the job it is interrupting. A cancellation or a finish that landed a
/// moment earlier already settled the row, and reviving it as `pending` would
/// hand a finished job back to be run a second time.
pub async fn hand_back_active_job(db: &DatabaseConnection, job_id: i64) -> Result<HandBack> {
    requeue_job_alone(db, job_id, Condition::all()).await
}

/// Whether `job` is one the embedded runner has begun: it is registered nowhere,
/// so its jobs name no runner.
pub fn is_of_the_embedded_runner(job: &pipeline_job::Model) -> bool {
    job.status == "running" && job.runner_id.is_none()
}

/// Put `job`, handed out and never started, back in the queue. Nothing of it
/// has run, so handing it out again runs it once. One that is no longer that is
/// left as it is.
pub async fn hand_back_unstarted_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
) -> Result<HandBack> {
    requeue_job_alone(db, job.id, same_attempt(job).add(status_is("assigned"))).await
}

/// The attempt of `job` as it was read: the same runner, the same hand-out. No
/// row is that of a job nobody was given, whose `runner_id` equals nothing.
pub(super) fn same_attempt(job: &pipeline_job::Model) -> Condition {
    Condition::all()
        .add(pipeline_job::Column::RunnerId.eq(job.runner_id))
        .add(pipeline_job::Column::Attempt.eq(job.attempt))
}

fn status_is(status: &str) -> SimpleExpr {
    pipeline_job::Column::Status.eq(status)
}

/// Why a runner takes no part in its jobs any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunnerGoes {
    /// It says that it stops, and does not say which jobs it holds: it is below
    /// protocol 9. It has stopped them by then.
    Stopped,
    /// It is deleted, and may be at work until it next asks the server anything.
    Removed,
}

impl RunnerGoes {
    /// What the log of a job says that ends with its runner.
    fn notice(self) -> &'static str {
        match self {
            Self::Stopped => {
                "[plombir-git] This job was ended: its runner was stopped while the job ran. How \
                 far the job got is unknown, so it is not run again by itself."
            }
            Self::Removed => {
                "[plombir-git] This job was ended: its runner was removed while the job ran. How \
                 far the job got is unknown, so it is not run again by itself."
            }
        }
    }
}

/// A job that ended with its runner, and what its end did to its pipeline: the
/// caller owes it what follows a finish, once the transaction is committed.
#[derive(Clone, Debug)]
pub struct EndedJob {
    pub job: pipeline_job::Model,
    pub transition: FinishRunnerJobTransition,
}

/// An unfinished job of a runner, and what is locked before it.
pub(crate) struct RunnerJob {
    job: pipeline_job::Model,
    pipeline_id: i64,
    of_an_agent_run: bool,
}

/// The unfinished jobs of these runners, by id. What locks they need is read from
/// it, so it comes before the first of them; whatever a runner took since then,
/// [`took_no_more`] finds.
pub(crate) async fn work_of_runners(
    db: &impl ConnectionTrait,
    runners: &[i64],
) -> Result<Vec<RunnerJob>> {
    let mut work = Vec::new();
    for runner_id in runners {
        for job in open_jobs_of_runner(db, *runner_id, None).await? {
            let of_an_agent_run = agent_pipeline_of_job(db, job.id).await?.is_some();
            work.push(RunnerJob {
                pipeline_id: pipeline_of_job(db, &job).await?,
                of_an_agent_run,
                job,
            });
        }
    }
    work.sort_by_key(|read| read.job.id);
    Ok(work)
}

/// Whether `work` is all that the runner was given.
///
/// Asked in the transaction that has just deleted its row or marked it `offline`,
/// at READ COMMITTED. A claim locks that row before it commits
/// ([`claim_pending_job`]): one that came first is committed and seen here, and
/// one that comes later finds no runner to give a job to.
pub(crate) async fn took_no_more(
    tx: &DatabaseTransaction,
    runner_id: i64,
    work: &[RunnerJob],
) -> Result<bool> {
    let open = open_jobs_of_runner(tx, runner_id, None).await?;
    Ok(open.iter().all(|job| {
        work.iter()
            .any(|read| read.job.id == job.id && read.job.attempt == job.attempt)
    }))
}

/// Settle the jobs of a runner that `goes`: one it never started goes back to the
/// queue, one it did start ends, with the reason in its log, as
/// [`fail_lost_job`] ends it. Nobody knows how far that one got, so it is not run
/// again by itself. The ones that ended are returned.
///
/// Such a runner sets a job `running` before it fetches the sources, so a job it
/// was still preparing ends too: the server cannot tell the two apart.
///
/// The caller marks the runner `offline` or deletes its row in the same
/// transaction. A job settled without that leaves a runner that seems to be at
/// work; the other way round, a job is left to a runner that is gone.
pub(crate) async fn take_back_runner_jobs(
    tx: &DatabaseTransaction,
    work: &[RunnerJob],
    goes: RunnerGoes,
) -> Result<Vec<EndedJob>> {
    let settled = settle_runner_work(tx, work, |job, _| {
        if job.status == "running" {
            JobGoes::Ends(goes)
        } else {
            JobGoes::Back
        }
    })
    .await?;
    Ok(settled.ended)
}

/// Settle the jobs of a runner that stops and says which jobs it holds, as
/// `(id, attempt)`: those go back to the queue, for it names none whose script it
/// began, and so does a job it never started. A `running` one it does not name
/// was some earlier process's: it may have run to its end, so it stays, and ends
/// as lost once nothing has been heard of it for long enough. Those of agent runs
/// that ended instead of going back are returned.
pub(crate) async fn hand_back_held_jobs(
    tx: &DatabaseTransaction,
    work: &[RunnerJob],
    held: &[(i64, Option<i64>)],
) -> Result<Vec<EndedJob>> {
    let settled = settle_runner_work(tx, work, |job, _| {
        let named = held.iter().any(|(id, attempt)| {
            *id == job.id && attempt.is_none_or(|attempt| attempt == job.attempt)
        });
        if job.status == "assigned" || named {
            JobGoes::Back
        } else {
            JobGoes::Nowhere
        }
    })
    .await?;
    Ok(settled.ended)
}

/// Hand back what a runner that stopped answering never started. One it did start may be running there still, so handing it out
/// again could run it twice; [`fail_lost_job`] ends it. That of an agent run is
/// failed here, as wherever an agent run's executor is lost.
pub(crate) async fn release_unreachable_runner_jobs(
    tx: &DatabaseTransaction,
    work: &[RunnerJob],
) -> Result<SettledWork> {
    settle_runner_work(tx, work, |job, of_an_agent_run| {
        if job.status == "assigned" || of_an_agent_run {
            JobGoes::Back
        } else {
            JobGoes::Nowhere
        }
    })
    .await
}

/// What becomes of an unfinished job when its runner goes.
enum JobGoes {
    /// Back to the queue; one of an agent run is failed ([`requeue_job`]).
    Back,
    Ends(RunnerGoes),
    Nowhere,
}

/// What became of the unfinished jobs of a runner.
#[derive(Debug, Default)]
pub struct SettledWork {
    /// How many are in the queue again.
    pub handed_back: u64,
    pub ended: Vec<EndedJob>,
}

/// Do with every job of `work` that is still open what `goes` says of it, which
/// is also told whether the job is an agent run's.
///
/// The pipelines are locked first, all of them and by id, then the stages, then
/// the jobs by id: with the pipeline of one job locked after another job, two of
/// these would wait for each other ([`lock_pipeline_for_transition`]). With its
/// pipeline locked, no job starts meanwhile, so what is read of it here holds.
async fn settle_runner_work(
    tx: &DatabaseTransaction,
    work: &[RunnerJob],
    goes: impl Fn(&pipeline_job::Model, bool) -> JobGoes,
) -> Result<SettledWork> {
    use std::collections::{BTreeMap, BTreeSet};

    const WHAT: &str = "the work of a runner";
    let ids: BTreeSet<i64> = work.iter().map(|read| read.pipeline_id).collect();
    let mut pipelines = BTreeMap::new();
    for id in ids {
        pipelines.insert(id, lock_pipeline_for_transition(tx, id, WHAT).await?);
    }
    let stages: BTreeSet<(i64, i64)> = work
        .iter()
        .map(|read| (read.job.stage_id, read.pipeline_id))
        .collect();
    for (stage_id, pipeline_id) in stages {
        lock_graph_for_stage_transition(tx, stage_id, pipeline_id, WHAT).await?;
    }
    let mut settled = SettledWork::default();
    for read in work {
        // The end of the one before may have ended this one: a matrix that
        // fails fast.
        let Some(job) = lock_same_attempt(tx, &read.job)
            .await?
            .filter(|job| matches!(job.status.as_str(), "assigned" | "running"))
        else {
            continue;
        };
        let runner_goes = match goes(&job, read.of_an_agent_run) {
            JobGoes::Nowhere => continue,
            JobGoes::Ends(runner_goes) if !read.of_an_agent_run => runner_goes,
            JobGoes::Back | JobGoes::Ends(_) => {
                let agent_pipeline = read.of_an_agent_run.then_some(read.pipeline_id);
                let as_read = same_attempt(&job).add(status_is(&job.status));
                match requeue_job(tx, job.id, agent_pipeline, as_read).await? {
                    HandBack::Queued => settled.handed_back += 1,
                    HandBack::Ended(ended) => settled.ended.push(*ended),
                    HandBack::Left => {}
                }
                continue;
            }
        };
        append_job_log_text(tx, job.id, runner_goes.notice()).await?;
        if let (RunnerGoes::Removed, Some(pipeline)) =
            (runner_goes, pipelines.get(&read.pipeline_id))
        {
            // It is told at its next request, and cannot report the end.
            pipeline_concurrency_ops::await_stop(tx, pipeline, &[(job.id, job.runner_id)]).await?;
        }
        let now = chrono::Utc::now().naive_utc();
        let transition = settle_and_roll_up(tx, &job, "failed", None, None, Some(now)).await?;
        settled.ended.push(EndedJob { job, transition });
    }
    Ok(settled)
}

/// Claim a CI job for a specific runner. Returns whether the claim landed.
///
/// This is a compare-and-swap, not a write: the `WHERE` names the exact state
/// the caller believed it was acting on — unclaimed work — and the database
/// decides the winner in one statement.
///
/// `poll_job` picks its candidate with `find_pending_job_matching_labels`
/// (`status = 'pending' AND runner_id IS NULL`) and writes afterwards, so
/// everything that can change in between has to be re-asserted here. A filter on
/// "still active work" covered only half of it: a *cancellation* landing in that
/// window was refused, but a competing **runner** was not — `assigned` is itself
/// an active status, so the second poller's write sailed through and overwrote
/// `runner_id`. Both runners had already been answered `200` with the job body;
/// the loser then found its own `/start` and `/finish` answered `404 job not
/// found`, because `assigned_job` matches on the runner the row now names. The
/// job it was told to run was never its own.
///
/// So the condition is the candidate query verbatim. `pending` alone would do in
/// production (nothing leaves a row `pending` with a runner still attached —
/// [`requeue_job`] nulls the column in the same statement), but the claim is a
/// safety property and it states both halves rather than leaning on that
/// invariant holding forever.
///
/// A refused claim is not an error: the row simply belongs to someone else now,
/// the pipeline was canceled, or the runner is gone ([`claim_pending_job`]).
/// `poll_job` looks for the next candidate.
///
/// The runner asks for work with this claim, so it is `online` first, as a poll
/// makes it.
pub async fn assign_job(db: &DatabaseConnection, job_id: i64, runner_id: i64) -> Result<bool> {
    crate::ops::runner_ops::mark_polling_runner_online(db, runner_id).await?;
    let Some(job) = get_job_without_log(db, job_id).await? else {
        return Ok(false);
    };
    assign_job_with_snapshot(db, &job, runner_id, None).await
}

/// Store the sealed secret mask snapshot of `job_id`, for a runner that starts
/// the job locally without going through [`assign_job_with_mask_snapshot`].
///
/// Only writes while the job is still `running` and fails unless exactly one
/// row was updated, so a late hand-out after a cancellation cannot restore a
/// cleared snapshot.
pub async fn set_job_mask_snapshot(
    db: &impl ConnectionTrait,
    job_id: i64,
    encrypted_snapshot: &str,
) -> Result<()> {
    let updated = pipeline_job::Entity::update_many()
        .col_expr(
            pipeline_job::Column::MaskSecretsEncrypted,
            Expr::value(Some(encrypted_snapshot.to_string())),
        )
        .filter(pipeline_job::Column::Id.eq(job_id))
        .filter(pipeline_job::Column::Status.eq("running"))
        .exec(db)
        .await
        .context("db: store sealed job mask snapshot")?;
    anyhow::ensure!(
        updated.rows_affected == 1,
        "cannot store sealed mask snapshot for job {job_id}: job is not running"
    );
    Ok(())
}

/// Claim a job and persist its sealed log mask in the same conditional write.
/// The runner must never receive secret values without the matching durable
/// snapshot; a refused claim stores neither ownership nor the snapshot.
///
/// `job` is the row that the answer to the runner was prepared from. The answer
/// names the attempt after that of `job`, so the claim is refused when the job was
/// handed out and came back since.
///
/// `hand_out` is what an agent run's job writes when it is handed out — its
/// token ([`assign_agent_job`]); `None` for every other job.
pub async fn assign_job_with_mask_snapshot(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    runner_id: i64,
    encrypted_snapshot: &str,
    hand_out: Option<HandOut<'_>>,
) -> Result<bool> {
    match hand_out {
        Some(hand_out) => assign_agent_job(db, job, runner_id, encrypted_snapshot, hand_out).await,
        None => assign_job_with_snapshot(db, job, runner_id, Some(encrypted_snapshot)).await,
    }
}

/// What a job writes in the transaction of the claim that hands it out.
pub type HandOutFn = dyn for<'t> Fn(
        &'t sea_orm::DatabaseTransaction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 't>>
    + Send
    + Sync;

/// A borrowed [`HandOutFn`].
pub type HandOut<'a> = &'a HandOutFn;

async fn assign_job_with_snapshot(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    runner_id: i64,
    encrypted_snapshot: Option<&str>,
) -> Result<bool> {
    keep_log_of_a_lost_attempt(db, job.id).await?;
    // A variant of a matrix with `max-parallel` is claimed under the graph
    // lock: two pollers that both saw one slot left must not both take it.
    let limited = match job.matrix_max_parallel {
        Some(limit) => {
            let stage = get_stage_by_id(db, job.stage_id)
                .await?
                .with_context(|| format!("stage {} of job {} is gone", job.stage_id, job.id))?;
            Some((limit, stage))
        }
        None => None,
    };
    crate::contention::retry_transaction("claim a job", || async {
        let tx = db.begin().await.context("db: begin job claim")?;
        let claimed = async {
            if let Some((limit, stage)) = &limited {
                lock_graph_for_stage_transition(&tx, stage.id, stage.pipeline_id, "matrix claim")
                    .await?;
                let has_room = crate::ops::pipeline_matrix_ops::below_max_parallel(
                    &tx,
                    stage.id,
                    job.matrix_group.as_deref(),
                    *limit,
                )
                .await?;
                if !has_room {
                    return Ok(false);
                }
            }
            claim_pending_job(&tx, job, runner_id, encrypted_snapshot).await
        }
        .await;
        end_claim(tx, claimed).await
    })
    .await
}

/// Claim agent run job `job` for `runner_id`, as
/// [`assign_job_with_mask_snapshot`] does, and — only when this claim is the
/// one that wins — run `hand_out` in the same transaction: the run's token is
/// written there, so a poller that lost the claim never wrote one, and the
/// winner's is never replaced by a loser's (card_47195d097b79).
///
/// The run is locked before the job is claimed, as the end of a run locks them
/// ([`lock_pipeline_for_transition`]). Of a hand-out and an end that meet, the
/// second waits for the first: it finds the job canceled and claims nothing, or
/// deletes the token the first one wrote.
async fn assign_agent_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    runner_id: i64,
    encrypted_snapshot: &str,
    hand_out: HandOut<'_>,
) -> Result<bool> {
    crate::contention::retry_transaction("claim an agent run job", || async {
        let run = super::agent_run_ops::run_id_of_job(db, job.id).await?;
        let tx = db.begin().await.context("db: begin agent run job claim")?;
        let claimed = async {
            if let Some(run_id) = run {
                super::agent_run_ops::lock_run(&tx, run_id).await?;
            }
            if !claim_pending_job(&tx, job, runner_id, Some(encrypted_snapshot)).await? {
                return Ok(false);
            }
            hand_out(&tx).await?;
            Ok(true)
        }
        .await;
        end_claim(tx, claimed).await
    })
    .await
}

/// Commit a claim that went through. One that did not is undone: the job may have
/// been claimed before it showed that the runner is gone.
async fn end_claim(tx: DatabaseTransaction, claimed: Result<bool>) -> Result<bool> {
    if matches!(claimed, Ok(true)) {
        tx.commit().await.context("db: commit a job claim")?;
    } else if let Err(rollback) = tx.rollback().await {
        tracing::error!(error = %format!("{rollback:#}"), "a job claim could not be rolled back");
    }
    claimed
}

/// Give `job`, still at the attempt it was read at, to the runner, in a transaction
/// that [`end_claim`] ends.
///
/// The runner's row is locked after the job's and has to be there, not `offline`.
/// The request that asks for work stays open for up to five minutes, and the
/// runner may have been removed or stopped since: it must not get the job and the
/// secrets in it. Whoever ends the runner waits for this lock, or has it, and
/// looks at its jobs once more after that ([`took_no_more`]).
async fn claim_pending_job(
    db: &DatabaseTransaction,
    job: &pipeline_job::Model,
    runner_id: i64,
    encrypted_snapshot: Option<&str>,
) -> Result<bool> {
    let now = chrono::Utc::now().naive_utc();
    let result = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job.id))
        .filter(pipeline_job::Column::Attempt.eq(job.attempt))
        .filter(pipeline_job::Column::Status.eq("pending"))
        .filter(pipeline_job::Column::RunnerId.is_null())
        // A held job or a matrix placeholder is never anyone's to run, even
        // through a candidate read before the hold was seen.
        .filter(pipeline_job::Column::DeferredCondition.is_null())
        .filter(pipeline_job::Column::DeferredMatrix.is_null())
        .col_expr(pipeline_job::Column::Status, Expr::value("assigned"))
        .col_expr(
            pipeline_job::Column::Attempt,
            Expr::col(pipeline_job::Column::Attempt).add(1),
        )
        .col_expr(pipeline_job::Column::LiveLogNext, Expr::value(0_i64))
        .col_expr(pipeline_job::Column::RunnerId, Expr::value(runner_id))
        .col_expr(
            pipeline_job::Column::MaskSecretsEncrypted,
            Expr::value(encrypted_snapshot.map(str::to_owned)),
        )
        .col_expr(pipeline_job::Column::UpdatedAt, Expr::value(now))
        .exec(db)
        .await
        .context("db: assign job")?;
    Ok(result.rows_affected > 0 && lock_live_runner(db, runner_id).await?)
}

// ── Concurrency Control ──────────────────────────────────────────

/// Lock one repository-local `concurrency.group` until the surrounding
/// transaction commits or rolls back.
///
/// The row is a durable lock identity, not state that has to be released. An
/// INSERT creates the identity for a new group; a conflicting UPSERT performs a
/// real `touched_at` update. PostgreSQL/MySQL therefore take the unique row's
/// write lock, while SQLite takes its normal transaction writer lock. The caller
/// must acquire this before reading active pipelines and keep the same
/// transaction through cancellation plus graph publication, otherwise the
/// empty-group check remains a check-then-insert race.
pub async fn acquire_pipeline_concurrency_lock(
    db: &impl ConnectionTrait,
    repo_id: i64,
    group: &str,
) -> Result<()> {
    lock_concurrency_key(db, repo_id, &concurrency_key(group)).await
}

/// [`acquire_pipeline_concurrency_lock`] by the key of the group.
pub(crate) async fn lock_concurrency_key(
    db: &impl ConnectionTrait,
    repo_id: i64,
    key: &str,
) -> Result<()> {
    let now = chrono::Utc::now();
    pipeline_concurrency_lock::Entity::insert(pipeline_concurrency_lock::ActiveModel {
        id: NotSet,
        repo_id: Set(repo_id),
        group_name: Set(key.to_owned()),
        touched_at: Set(now),
    })
    .on_conflict(
        OnConflict::columns([
            pipeline_concurrency_lock::Column::RepoId,
            pipeline_concurrency_lock::Column::GroupName,
        ])
        .update_column(pipeline_concurrency_lock::Column::TouchedAt)
        .to_owned(),
    )
    .exec_without_returning(db)
    .await
    .context("db: acquire pipeline concurrency-group lock")?;
    Ok(())
}

/// Count the jobs a runner is executing right now, across every executor.
///
/// The row is the only place both executors agree: the external-runner
/// `start_job` handler and the embedded runner's `start_job_if_active` write
/// the same `running` status, and every path out of it — finish, settle,
/// watchdog reset — writes something else. Counting it is therefore the one
/// answer that holds on an instance with external runners, on one without, and
/// on one running both; the `ci_jobs_running` gauge used to be hand-summed from
/// the external path alone and could not (card_e309fbb5a3fd).
pub async fn count_running_jobs(db: &DatabaseConnection) -> Result<u64> {
    pipeline_job::Entity::find()
        .filter(pipeline_job::Column::Status.eq("running"))
        .count(db)
        .await
        .context("db: count running jobs")
}

/// Count active (pending + running) pipelines for a repository.
pub async fn count_active_pipelines(db: &DatabaseConnection, repo_id: i64) -> Result<usize> {
    let count = pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::Status.is_in([
            "pending",
            "running",
            "manual",
            "waiting_approval",
        ]))
        .count(db)
        .await
        .context("db: count active pipelines")? as usize;
    Ok(count)
}

/// Whether a push of `commit_sha` to `ref_name` has had its pipeline, whatever
/// became of it.
pub async fn push_pipeline_exists(
    db: &impl ConnectionTrait,
    repo_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<bool> {
    Ok(pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::CommitSha.eq(commit_sha))
        .filter(exact::eq(
            db.get_database_backend(),
            pipeline::Column::RefName,
            ref_name,
        ))
        .filter(pipeline::Column::TriggerType.eq("push"))
        .one(db)
        .await
        .context("db: look for the push pipeline of a commit")?
        .is_some())
}

/// Whether a push pipeline of `commit_sha` that `triggered_by` caused was made from
/// `since` until `until`.
pub async fn push_pipeline_was_made(
    db: &impl ConnectionTrait,
    repo_id: i64,
    commit_sha: &str,
    triggered_by: Option<i64>,
    since: chrono::DateTime<chrono::Utc>,
    until: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let cause = match triggered_by {
        Some(user_id) => pipeline::Column::TriggeredBy.eq(user_id),
        None => pipeline::Column::TriggeredBy.is_null(),
    };
    Ok(pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::CommitSha.eq(commit_sha))
        .filter(pipeline::Column::TriggerType.eq("push"))
        .filter(cause)
        .filter(pipeline::Column::CreatedAt.gte(since.naive_utc()))
        .filter(pipeline::Column::CreatedAt.lte(until.naive_utc()))
        .one(db)
        .await
        .context("db: look for a push pipeline of a time")?
        .is_some())
}

/// Find active pipelines on a specific git ref (branch/tag).
pub async fn find_active_pipelines_by_ref(
    db: &DatabaseConnection,
    repo_id: i64,
    ref_name: &str,
) -> Result<Vec<pipeline::Model>> {
    active_on_ref_query(db.get_database_backend(), repo_id, ref_name)
        .all(db)
        .await
        .context("db: find active pipelines by ref")
}

pub(crate) fn active_on_ref_query(
    backend: DbBackend,
    repo_id: i64,
    ref_name: &str,
) -> Select<pipeline::Entity> {
    pipeline::Entity::find()
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(exact::eq(backend, pipeline::Column::RefName, ref_name))
        .filter(pipeline::Column::Status.is_in([
            "pending",
            "running",
            "manual",
            "waiting_approval",
        ]))
        .order_by_asc(pipeline::Column::Id)
}

/// Cancel a pipeline and its active stages/jobs atomically.
///
/// A cancellation acknowledgement is a claim about the entire execution graph,
/// not just its root row. Keep every write in one transaction so a failed child
/// read or update cannot leave an active job beneath a canceled pipeline.
/// Returns whether the pipeline was actually transitioned to "canceled".
///
/// Retried through [`crate::contention::retry_transaction`], because this
/// transaction reads the graph before it writes it and every caller is a
/// *compensating* one: the
/// state change that made the run pointless — a PR leaving `open`, a queue
/// attempt losing its ownership race — is already committed by the time the
/// cancel runs, so the callers treat a failure here as best-effort and log it
/// rather than unwind. That is the right call for a cancel that genuinely
/// cannot happen, and the wrong one for a transaction refused because another
/// connection committed a byte while it held a read snapshot: without a retry,
/// ordinary write contention leaves a live pipeline handing real jobs to real
/// runners for a question nobody will read the answer to, and nothing in the
/// system comes back for it (card_dce331265c10).
pub async fn cancel_pipeline_chain(db: &DatabaseConnection, pipeline_id: i64) -> Result<bool> {
    crate::contention::retry_transaction("cancel a pipeline graph", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin pipeline cancellation transaction")?;

        match cancel_pipeline_chain_in_transaction(&tx, pipeline_id).await {
            Ok(canceled) => {
                tx.commit()
                    .await
                    .context("db: commit pipeline cancellation transaction")?;
                Ok(canceled)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        error = %format!("{rollback_error:#}"),
                        "pipeline cancellation failed and its transaction could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// Cancel a pipeline graph through a transaction already owned by the caller.
///
/// This is public for `rg-ci`'s concurrency-group publication transaction: the
/// old graph must be canceled under the same group lock and commit boundary as
/// its replacement. Callers that do not already own a transaction should use
/// [`cancel_pipeline_chain`].
pub async fn cancel_pipeline_chain_in_transaction(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<bool> {
    settle_pipeline_chain_in_transaction(db, pipeline_id, "canceled", None).await
}

/// Cancel, through the caller's transaction, a pipeline that never got its
/// turn. `reason` goes to the log of each of its jobs, where a person looks for
/// why nothing ran.
pub(crate) async fn cancel_waiting_pipeline_in_transaction(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    reason: &str,
) -> Result<bool> {
    settle_pipeline_chain_in_transaction(db, pipeline_id, "canceled", Some(reason)).await
}

/// Settle a pipeline graph that never got to run, as one transition.
///
/// The runner reaches this when the reason for the work is gone before any of
/// it started — `prepare_workspace` could not lay down a worktree, so not one
/// job will execute. Settling only the pipeline row leaves `failed` standing
/// over stages and jobs that still call themselves `pending`: nothing will ever
/// pick them up (`pending_jobs_query` refuses a job whose pipeline left
/// `pending`/`running`), so the API and the UI show work as waiting that no
/// longer exists, and the job carries no reason a reader can act on.
///
/// `log` is written onto every job that was still active, because the job row
/// is where a person looks for why their pipeline did nothing.
pub async fn fail_pipeline_chain(
    db: &DatabaseConnection,
    pipeline_id: i64,
    log: &str,
) -> Result<bool> {
    crate::contention::retry_transaction("fail a pipeline graph", || async {
        let tx = db
            .begin()
            .await
            .context("db: begin pipeline failure transaction")?;

        match settle_pipeline_chain_in_transaction(&tx, pipeline_id, "failed", Some(log)).await {
            Ok(failed) => {
                tx.commit()
                    .await
                    .context("db: commit pipeline failure transaction")?;
                Ok(failed)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        error = %format!("{rollback_error:#}"),
                        "pipeline failure cascade could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// Move every still-active row of one pipeline graph to `status`.
///
/// Children first, for the same reason [`skip_embedded_stage`] settles that
/// way: within the transaction the order is invisible, but a reader stepping
/// through it should never see a terminal parent above an active child.
///
/// The pipeline's own status is the gate: a graph whose root already settled is
/// left exactly as it is and the call answers `false`. That is what makes a
/// replay — a second cancellation, a runner retried after its first failure —
/// harmless rather than a second set of writes over somebody else's verdict.
///
/// Every row is read under its lock, the pipeline first, then its stages and
/// their jobs, each by id: the order they are written in and every other
/// transition of the graph locks them in. The lock is not only against others.
/// On MySQL a plain read answers from the snapshot the caller's transaction
/// took with its first one, where a graph published since is not there; only a
/// locking read sees it (card_6a3d63af7ea7). So nothing here reads a row any
/// other way, the writes included.
async fn settle_pipeline_chain_in_transaction(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    status: &str,
    log: Option<&str>,
) -> Result<bool> {
    let pipeline = pipeline::Entity::find_by_id(pipeline_id)
        .lock_exclusive()
        .one(db)
        .await
        .context("db: lock the pipeline to settle")?;
    let Some(pipeline) = pipeline.filter(|row| is_active_pipeline_work(&row.status)) else {
        return Ok(false);
    };
    let stages: Vec<i64> = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .order_by_asc(pipeline_stage::Column::Id)
        .lock_exclusive()
        .into_tuple()
        .all(db)
        .await
        .context("db: lock the stages of the pipeline to settle")?;
    let jobs: Vec<(i64, String, Option<i64>)> = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .column(pipeline_job::Column::Status)
        .column(pipeline_job::Column::RunnerId)
        .filter(pipeline_job::Column::StageId.is_in(stages.iter().copied()))
        .order_by_asc(pipeline_job::Column::Id)
        .lock_exclusive()
        .into_tuple()
        .all(db)
        .await
        .context("db: lock the jobs of the pipeline to settle")?;
    let to_stop: Vec<(i64, Option<i64>)> = jobs
        .iter()
        .filter(|(_, status, _)| pipeline_concurrency_ops::is_at_work(status))
        .map(|(id, _, runner_id)| (*id, *runner_id))
        .collect();
    let active_jobs: Vec<i64> = jobs
        .into_iter()
        .filter(|(_, status, _)| is_active_pipeline_work(status))
        .map(|(id, _, _)| id)
        .collect();

    let now = chrono::Utc::now().naive_utc();
    pipeline_job::Entity::update_many()
        .col_expr(pipeline_job::Column::Status, Expr::value(status))
        .col_expr(
            pipeline_job::Column::ExitCode,
            Expr::value(Option::<i32>::None),
        )
        .col_expr(pipeline_job::Column::UpdatedAt, Expr::value(now))
        .col_expr(pipeline_job::Column::FinishedAt, Expr::value(now))
        .col_expr(
            pipeline_job::Column::LiveLogNext,
            Expr::value(LIVE_LOG_IS_OVER),
        )
        .col_expr(
            pipeline_job::Column::MaskSecretsEncrypted,
            Expr::value(Option::<String>::None),
        )
        .filter(pipeline_job::Column::Id.is_in(active_jobs.iter().copied()))
        .exec(db)
        .await
        .context("db: settle the jobs of a pipeline")?;
    pipeline_concurrency_ops::await_stop(db, &pipeline, &to_stop).await?;
    super::pipeline_step_ops::end_open_steps(db, &active_jobs, now).await?;
    if let Some(log) = log {
        // As in `settle_job_if_active`: what the interrupted attempts of a job
        // logged stays, and the reason follows it.
        for job_id in active_jobs {
            replace_attempt_log(db, job_id, log).await?;
        }
    }
    pipeline_stage::Entity::update_many()
        .col_expr(pipeline_stage::Column::Status, Expr::value(status))
        .col_expr(pipeline_stage::Column::FinishedAt, Expr::value(now))
        .filter(pipeline_stage::Column::Id.is_in(stages))
        .filter(pipeline_stage::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .exec(db)
        .await
        .context("db: settle the stages of a pipeline")?;
    pipeline::Entity::update_many()
        .col_expr(pipeline::Column::Status, Expr::value(status))
        .col_expr(pipeline::Column::FinishedAt, Expr::value(now))
        .filter(pipeline::Column::Id.eq(pipeline_id))
        .exec(db)
        .await
        .context("db: settle a pipeline")?;
    Ok(true)
}

/// The statuses a pipeline, stage or job can still leave under its own power.
///
/// Everything else — `success`, `failed`/`failure`/`error`, `skipped`,
/// `canceled` — is terminal. `assigned` belongs here: a job handed to a runner
/// but not yet started is work in flight, and a cancellation that walked past
/// it left a runner about to report a result for a pipeline the server had
/// already answered `canceled` for.
pub const ACTIVE_WORK_STATUSES: [&str; 5] = [
    "pending",
    "assigned",
    "running",
    "manual",
    "waiting_approval",
];

pub fn is_active_pipeline_work(status: &str) -> bool {
    ACTIVE_WORK_STATUSES.contains(&status)
}

/// The statuses of a pipeline that a runner may go on with.
///
/// `manual` and `waiting_approval` are active too, but such a pipeline waits for
/// a person: whoever releases it makes it `pending` and brings a runner.
const RUNNABLE_PIPELINE_STATUSES: [&str; 2] = ["pending", "running"];

pub fn is_runnable_pipeline(status: &str) -> bool {
    RUNNABLE_PIPELINE_STATUSES.contains(&status)
}

/// Whether a row has finished — the definition the roll-up asks for.
///
/// The complement of [`is_active_pipeline_work`], and deliberately *derived*
/// from it rather than spelled out a second time. Four roll-up sites used to
/// carry their own literal list of terminal statuses, and they had already
/// drifted: one of them omitted `canceled` while its three neighbours
/// included it, so the same status was "finished" to one reader of a row and
/// "still running" to another (card_39bf6a755499). A status added to the column
/// now has exactly one place to be classified.
pub fn is_finished_pipeline_work(status: &str) -> bool {
    !is_active_pipeline_work(status)
}

/// The statuses of a finished row that did *not* succeed.
///
/// `canceled` counts. It is not a failure in the sense of "the code is broken",
/// but the question here is narrower — may this be called a success? — and the
/// answer for work somebody stopped is no.
const UNSUCCESSFUL_OUTCOMES: [&str; 4] = ["failure", "failed", "error", "canceled"];

/// Whether the pipeline still owns its own execution.
///
/// A worker that started before a cancellation has no other way to notice it:
/// its stage/job snapshot predates the cascade.
pub async fn pipeline_is_active(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<bool> {
    Ok(get_pipeline(db, pipeline_id)
        .await?
        .is_some_and(|pipeline| is_active_pipeline_work(&pipeline.status)))
}

// ── Terminal-status guards ───────────────────────────────────────
//
// A cancellation is transactional at the moment it answers, but it does not
// stop a worker that already holds the job. The worker comes back with
// `success`/`failed` from a snapshot taken before the cascade, and an
// unconditional write walks the whole chain back out of `canceled` — a false
// acknowledgement that also releases success hooks and auto-merge.
//
// So the terminal write is a condition, not a command: it lands only while the
// row is still active work, or when it would rewrite the status the row
// already carries (which is what makes a runner's `finish` retry idempotent
// rather than a conflict). One statement each — a read-then-write leaves
// exactly the window the cancellation lands in.

fn still_settleable<C: ColumnTrait>(status_column: C, status: &str) -> Condition {
    // One outcome, two words: servers before `m20261226_000010` stored a failed
    // job as its external runner spelled it. An older server beside this one
    // still does.
    let failed = ["failed", "failure"];
    let same_outcome = if failed.contains(&status) {
        failed.to_vec()
    } else {
        vec![status]
    };
    Condition::any()
        .add(status_column.is_in(ACTIVE_WORK_STATUSES))
        .add(status_column.is_in(same_outcome))
}

/// Record a job's result unless the job has already settled as something else.
///
/// Returns `false` when the row was left untouched — the caller is reporting on
/// work the server has disowned and must not cascade it further.
pub async fn settle_job_if_active(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    exit_code: Option<i32>,
    log: Option<&str>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<bool> {
    let now = chrono::Utc::now().naive_utc();
    let mut update = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(id))
        .filter(still_settleable(pipeline_job::Column::Status, status))
        .col_expr(pipeline_job::Column::Status, Expr::value(status))
        .col_expr(pipeline_job::Column::ExitCode, Expr::value(exit_code))
        .col_expr(pipeline_job::Column::UpdatedAt, Expr::value(now));
    if let Some(finished_at) = finished_at {
        update = update.col_expr(pipeline_job::Column::FinishedAt, Expr::value(finished_at));
    }
    if is_finished_pipeline_work(status) {
        update = update
            .col_expr(
                pipeline_job::Column::LiveLogNext,
                Expr::value(LIVE_LOG_IS_OVER),
            )
            .col_expr(
                pipeline_job::Column::MaskSecretsEncrypted,
                Expr::value(Option::<String>::None),
            );
    }
    let settled = update
        .exec(db)
        .await
        .context("db: settle job result")?
        .rows_affected
        > 0;
    if settled && is_finished_pipeline_work(status) {
        super::pipeline_step_ops::end_open_steps(db, &[id], finished_at.unwrap_or(now)).await?;
    }
    if let Some(log) = log.filter(|_| settled) {
        // What was streamed while the job ran (`stream_job_log`) is superseded
        // by the log it ended with, as a replacement is.
        replace_attempt_log(db, id, log).await?;
    }
    Ok(settled)
}

/// Database result of one external-runner completion.
///
/// Side effects deliberately do not live here. Artifact cleanup, metrics and
/// merge hooks consume this receipt only after the transaction has committed.
#[derive(Clone, Debug, Default)]
pub struct FinishRunnerJobTransition {
    pub job_settled: bool,
    pub job_completed_now: bool,
    pub completed_pipeline: Option<pipeline::Model>,
    pub pipeline_completed_now: bool,
}

/// Start an external runner's job, and with it the stage and the pipeline it
/// is the first job of.
///
/// The embedded runner marks each of the three `running` as it walks the
/// graph. Nobody walks it for an external runner, whose pipeline used to stay
/// `pending`, with no start, until its last job ended. Only a `pending` stage
/// or pipeline moves: a gate holds, and a start once written stays.
///
/// A job that runs again runs its steps again, so they are `pending` once more;
/// a start repeated for a job that is running already writes nothing.
///
/// The runner is `busy` by the same transaction, a repeated start included.
///
/// Returns `false`, with nothing written, when the job has settled already or is
/// no longer the attempt `job` was read at, and when the runner was removed or
/// stopped: it must not begin a job that whoever ended the runner has settled or
/// is about to.
pub async fn start_runner_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    started_at: chrono::NaiveDateTime,
) -> Result<bool> {
    let (job_id, stage_id) = (job.id, job.stage_id);
    crate::contention::retry_transaction("start a runner pipeline job", || async {
        let pipeline_id = pipeline_of_job(db, job).await?;
        let tx = db
            .begin()
            .await
            .context("db: begin runner job start transaction")?;

        let transition = async {
            let stage =
                lock_graph_for_stage_transition(&tx, stage_id, pipeline_id, "runner job start")
                    .await?;
            let Some(current) = lock_same_attempt(&tx, job).await? else {
                return Ok(false);
            };
            let Some(runner_id) = current.runner_id else {
                return Ok(false);
            };
            if current.status == "running" {
                // The runner did not hear the first answer. The job started
                // then, and may have reported steps since.
                return mark_starting_runner_busy(&tx, runner_id).await;
            }
            if !start_job_if_active(&tx, job_id, Some(started_at)).await? {
                return Ok(false);
            }
            super::pipeline_step_ops::reset_job_steps(&tx, job_id).await?;
            if stage.status == "pending" {
                let since = stage.started_at.is_none().then_some(started_at);
                settle_stage_if_active(&tx, stage_id, "running", since, None).await?;
            }
            let pipeline = get_pipeline(&tx, pipeline_id).await?.ok_or_else(|| {
                anyhow::anyhow!("pipeline {pipeline_id} disappeared as job {job_id} started")
            })?;
            if pipeline.status == "pending" {
                let since = pipeline.started_at.is_none().then_some(started_at);
                settle_pipeline_if_active(&tx, pipeline_id, "running", since, None).await?;
            }
            // The runner is locked last, as everywhere.
            mark_starting_runner_busy(&tx, runner_id).await
        }
        .await;

        if matches!(transition, Ok(false)) {
            // The job may have been started before it showed that the runner is gone.
            tx.rollback()
                .await
                .context("db: roll back a refused runner job start")?;
            return Ok(false);
        }
        commit_or_roll_back(tx, transition, job_id, "runner job start").await
    })
    .await
}

/// The row of `job`, locked, while it is still the attempt `job` was read at.
///
/// A runner's report is checked against the row before the transaction that
/// applies it. In between the job may have been handed back and claimed again,
/// by the same runner after a restart too, and what the report says about the
/// first attempt must not settle the second.
///
/// It comes without its log ([`get_job_without_log`]).
async fn lock_same_attempt(
    tx: &DatabaseTransaction,
    job: &pipeline_job::Model,
) -> Result<Option<pipeline_job::Model>> {
    without_log(pipeline_job::Entity::find_by_id(job.id))
        .filter(same_attempt(job))
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock a runner's job")
}

/// Settle an external-runner job and roll its graph up in one transaction.
///
/// Marking the runner ready is part of the receipt returned to the runner: a
/// successful job write with a still-busy runner is not a completed finish.
/// Replaying the same terminal status remains safe because
/// [`settle_job_if_active`] intentionally accepts an identical status.
///
/// A replay repeats the exit code too. A job the server ended itself
/// ([`fail_lost_job`]) is `failed` without one, so a late `failed` of the runner
/// that lost it is another answer and is not taken.
///
/// The runner turns `online` only from `busy`, and only when it runs nothing
/// else: the report may come from a process the server has given up on, whose
/// registration is offline by now or at another job.
///
/// A report about a job the server has ended meanwhile says that the runner has
/// stopped it, and the job no longer keeps its concurrency group busy.
///
/// Nothing is written when the job is no longer the attempt `job` was read at.
pub async fn finish_runner_job(
    db: &DatabaseConnection,
    runner_id: i64,
    job: &pipeline_job::Model,
    status: &str,
    exit_code: Option<i32>,
    log: Option<&str>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<FinishRunnerJobTransition> {
    crate::contention::retry_transaction("finish a runner pipeline job", || async {
        let pipeline_id = pipeline_of_job(db, job).await?;
        let tx = db
            .begin()
            .await
            .context("db: begin runner job finish transaction")?;
        let transition = async {
            lock_graph_for_stage_transition(&tx, job.stage_id, pipeline_id, "runner job finish")
                .await?;
            let Some(current) = lock_same_attempt(&tx, job).await? else {
                return Ok(FinishRunnerJobTransition::default());
            };
            let ended_before = !is_active_pipeline_work(&current.status);
            if ended_before {
                pipeline_concurrency_ops::has_stopped(&tx, current.id).await?;
            }
            let transition = if ended_before && current.exit_code != exit_code {
                FinishRunnerJobTransition::default()
            } else {
                settle_and_roll_up(&tx, &current, status, exit_code, log, finished_at).await?
            };
            free_runner_without_jobs(&tx, runner_id).await?;
            Ok(transition)
        }
        .await;
        commit_or_roll_back(tx, transition, job.id, "runner job finish").await
    })
    .await
}

/// End a `running` job whose runner does not have it any more: `failed`, with
/// `reason` at the end of its log, and the graph rolled up as after any other
/// failure. It is not handed back, because how far it got is unknown, and a
/// deploy must not run a second time on a guess; whoever knows starts it again.
///
/// `None`, with nothing written, when anything was heard of the job since `job`
/// was read. A job of an agent run ends as [`fail_agent_run_job`] ends it, and it
/// is `None` too when that finds the pipeline over.
pub async fn fail_lost_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    reason: &str,
) -> Result<Option<FinishRunnerJobTransition>> {
    fail_unheard_job(db, job, reason, None).await
}

/// [`fail_lost_job`] for a runner that is given up, `last_word` being the
/// `last_seen_at` it was judged by. `None` as well when the runner has said
/// anything since, which says that it is there, also about a job it began or
/// named only then.
pub async fn fail_job_of_silent_runner(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    reason: &str,
    last_word: chrono::DateTime<chrono::Utc>,
) -> Result<Option<FinishRunnerJobTransition>> {
    fail_unheard_job(db, job, reason, Some(last_word)).await
}

async fn fail_unheard_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    reason: &str,
    last_word: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<FinishRunnerJobTransition>> {
    crate::contention::retry_transaction("end a job its runner lost", || async {
        let pipeline_id = pipeline_of_job(db, job).await?;
        let tx = db.begin().await.context("db: begin lost job transaction")?;
        let ended = async {
            lock_graph_for_stage_transition(&tx, job.stage_id, pipeline_id, "end of a lost job")
                .await?;
            let unheard_of = lock_same_attempt(&tx, job).await?.filter(|current| {
                current.status == "running" && current.updated_at == job.updated_at
            });
            let Some(current) = unheard_of else {
                return Ok(None);
            };
            // After the job, as in a heartbeat.
            if let (Some(last_word), Some(runner_id)) = (last_word, current.runner_id) {
                if !super::runner_ops::lock_silent_runner(&tx, runner_id, last_word).await? {
                    return Ok(None);
                }
            }
            let transition = match fail_agent_run_job(&tx, &current).await? {
                Some(transition) if !transition.job_settled => return Ok(None),
                Some(transition) => transition,
                None => {
                    append_job_log_text(&tx, current.id, reason).await?;
                    let now = chrono::Utc::now().naive_utc();
                    settle_and_roll_up(&tx, &current, "failed", None, None, Some(now)).await?
                }
            };
            if let Some(runner_id) = current.runner_id {
                free_runner_without_jobs(&tx, runner_id).await?;
            }
            Ok(Some(transition))
        }
        .await;
        commit_or_roll_back(tx, ended, job.id, "end of a lost job").await
    })
    .await
}

/// End a `pending` job that no runner may be handed: `failed`, with `reason` in
/// its log, and the graph rolled up as after any other failure. `None`, with
/// nothing written, when a runner or anybody else had it first.
pub async fn fail_waiting_job(
    db: &DatabaseConnection,
    job: &pipeline_job::Model,
    reason: &str,
) -> Result<Option<FinishRunnerJobTransition>> {
    crate::contention::retry_transaction("end a waiting job", || async {
        let pipeline_id = pipeline_of_job(db, job).await?;
        let tx = db
            .begin()
            .await
            .context("db: begin waiting job transaction")?;
        let ended = async {
            lock_graph_for_stage_transition(&tx, job.stage_id, pipeline_id, "end of a waiting job")
                .await?;
            // Nobody was given it, so it is no attempt of a runner's
            // ([`lock_same_attempt`]).
            let waiting = pipeline_job::Entity::find_by_id(job.id)
                .filter(status_is("pending"))
                .filter(pipeline_job::Column::Attempt.eq(job.attempt))
                .lock_exclusive()
                .one(&tx)
                .await
                .context("db: lock a waiting job")?;
            let Some(current) = waiting else {
                return Ok(None);
            };
            append_job_log_text(&tx, current.id, reason).await?;
            let now = chrono::Utc::now().naive_utc();
            settle_and_roll_up(&tx, &current, "failed", None, None, Some(now))
                .await
                .map(Some)
        }
        .await;
        commit_or_roll_back(tx, ended, job.id, "end of a waiting job").await
    })
    .await
}

/// Turn a `busy` runner `online` once no job of its is `running` any more.
async fn free_runner_without_jobs(tx: &DatabaseTransaction, runner_id: i64) -> Result<()> {
    let still_running = pipeline_job::Entity::find()
        .filter(pipeline_job::Column::RunnerId.eq(Some(runner_id)))
        .filter(pipeline_job::Column::Status.eq("running"))
        .count(tx)
        .await
        .context("db: count the jobs a runner still runs")?;
    if still_running == 0 {
        mark_busy_runner_online(tx, runner_id).await?;
    }
    Ok(())
}

/// The pipeline of `job`, read ahead of the transaction whose first lock it is.
async fn pipeline_of_job(db: &impl ConnectionTrait, job: &pipeline_job::Model) -> Result<i64> {
    Ok(get_stage_by_id(db, job.stage_id)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "pipeline stage {} of job {} disappeared",
                job.stage_id,
                job.id
            )
        })?
        .pipeline_id)
}

async fn commit_or_roll_back<T>(
    tx: DatabaseTransaction,
    outcome: Result<T>,
    job_id: i64,
    transition: &'static str,
) -> Result<T> {
    match outcome {
        Ok(outcome) => {
            tx.commit()
                .await
                .with_context(|| format!("db: commit {transition}"))?;
            Ok(outcome)
        }
        Err(error) => {
            if let Err(rollback_error) = tx.rollback().await {
                tracing::error!(
                    job_id,
                    transition,
                    error = %format!("{rollback_error:#}"),
                    "a runner job transition failed and its transaction could not be rolled back"
                );
            }
            Err(error)
        }
    }
}

/// Settle `job`, whose row and graph the caller has locked, and roll its stage
/// and pipeline up.
async fn settle_and_roll_up(
    tx: &DatabaseTransaction,
    job: &pipeline_job::Model,
    status: &str,
    exit_code: Option<i32>,
    log: Option<&str>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<FinishRunnerJobTransition> {
    let was_active = is_active_pipeline_work(&job.status);
    // A finish repeated for a job that has ended does not move its end.
    let finished_at = finished_at.filter(|_| was_active);
    if !settle_job_if_active(tx, job.id, status, exit_code, log, finished_at).await? {
        return Ok(FinishRunnerJobTransition::default());
    }
    crate::ops::pipeline_matrix_ops::cancel_fail_fast_siblings(tx, job, status).await?;

    let mut transition = FinishRunnerJobTransition {
        job_settled: true,
        job_completed_now: was_active,
        ..Default::default()
    };
    if try_update_stage(tx, job.stage_id).await?.is_none() {
        return Ok(transition);
    }
    let missing = |what: &str| anyhow::anyhow!("{what} of job {} disappeared", job.id);
    let pipeline_id = get_stage_by_id(tx, job.stage_id)
        .await?
        .ok_or_else(|| missing("the stage"))?
        .pipeline_id;
    let before = get_pipeline(tx, pipeline_id)
        .await?
        .ok_or_else(|| missing("the pipeline"))?;
    if try_update_pipeline(tx, pipeline_id).await?.is_some() {
        let after = get_pipeline(tx, pipeline_id)
            .await?
            .ok_or_else(|| missing("the pipeline"))?;
        transition.pipeline_completed_now = before.status != after.status;
        transition.completed_pipeline = Some(after);
    } else {
        pause_at_reached_gate(tx, pipeline_id).await?;
    }
    Ok(transition)
}

// ── Embedded runner graph transitions ────────────────────────
//
// The in-process runner is the executor on a default installation, and it
// walks its own graph: it settles a job, later settles the stage from a local
// accumulator, and later still settles the pipeline. Every gap between those
// writes is a state a fault can stop in — a terminal child under an active
// parent, or the reverse — and the runner cannot simply be restarted from it,
// because its next pass reads the statuses it already moved.
//
// These four ops are the transitions the runner is *required* to publish
// whole. They deliberately mirror `finish_runner_job`: same lock order
// (pipeline, then stage), same conditional terminal fencing, and a receipt the
// caller consumes only after the commit, so metrics and merge hooks cannot
// fire for a transition the database rejected.

/// Database result of one embedded-runner job completion.
///
/// `stage_status` / `pipeline_status` carry the roll-up this very write made
/// due, and are `None` when the level was left for a later job. Side effects
/// live in the caller: the receipt is returned after the commit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EmbeddedJobTransition {
    pub job_settled: bool,
    pub stage_status: Option<String>,
    pub pipeline_status: Option<String>,
}

/// What the in-process runner did to a stage as a whole.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmbeddedStageTransition {
    /// The stage had not settled as something else before.
    pub stage_settled: bool,
    /// What the pipeline came to, when this was the end of it.
    pub pipeline_status: Option<String>,
}

/// Settle an in-process job and roll its graph up in one transaction.
///
/// The roll-up is the same one the external-runner path uses
/// ([`try_update_stage`] / [`try_update_pipeline`]), so a stage this write
/// completes never outlives the transaction as `running` with every job
/// terminal underneath it. The runner still writes its own stage and pipeline
/// verdict afterwards; those writes then confirm a status that already agrees
/// rather than opening a second window.
#[allow(clippy::too_many_arguments)]
pub async fn finish_embedded_job(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    job_id: i64,
    status: &str,
    exit_code: Option<i32>,
    log: Option<&str>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<EmbeddedJobTransition> {
    run_embedded_graph_transaction(
        db,
        pipeline_id,
        stage_id,
        "embedded job finish",
        |tx| async move {
            let step = async {
                let job = get_job_without_log(&tx, job_id).await?;
                if job.as_ref().is_some_and(|job| job.stage_id != stage_id) {
                    anyhow::bail!("pipeline job {job_id} does not belong to stage {stage_id}");
                }
                if !settle_job_if_active(&tx, job_id, status, exit_code, log, finished_at).await? {
                    return Ok(EmbeddedJobTransition::default());
                }
                if let Some(job) = &job {
                    crate::ops::pipeline_matrix_ops::cancel_fail_fast_siblings(&tx, job, status)
                        .await?;
                }
                let stage_status = try_update_stage(&tx, stage_id).await?;
                let pipeline_status = match stage_status {
                    Some(_) => try_update_pipeline(&tx, pipeline_id).await?,
                    None => None,
                };
                Ok(EmbeddedJobTransition {
                    job_settled: true,
                    stage_status,
                    pipeline_status,
                })
            }
            .await;
            (tx, step)
        },
    )
    .await
}

/// Settle a stage the in-process runner has finished walking, and roll the
/// pipeline up when that stage was the last one.
///
/// `stage_settled` is `false` when the stage had already settled as something else —
/// a cancellation that landed mid-stage — which the runner reads as "this
/// pipeline is no longer mine".
pub async fn settle_embedded_stage(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    status: &str,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<EmbeddedStageTransition> {
    run_embedded_graph_transaction(
        db,
        pipeline_id,
        stage_id,
        "embedded stage settle",
        |tx| async move {
            let step = async {
                if !settle_stage_if_active(&tx, stage_id, status, None, finished_at).await? {
                    return Ok(EmbeddedStageTransition::default());
                }
                let pipeline_status = try_update_pipeline(&tx, pipeline_id).await?;
                Ok(EmbeddedStageTransition {
                    stage_settled: true,
                    pipeline_status,
                })
            }
            .await;
            (tx, step)
        },
    )
    .await
}

/// Mark a stage and every job in it `skipped`, as one transition.
///
/// Children first: a stage published `skipped` over jobs still calling
/// themselves `pending` is a graph the scheduler reads as work outstanding
/// under a stage nobody will walk again. The pipeline rolls up here too,
/// because skipping the last stage is what finishes the run.
pub async fn skip_embedded_stage(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
) -> Result<EmbeddedStageTransition> {
    run_embedded_graph_transaction(
        db,
        pipeline_id,
        stage_id,
        "embedded stage skip",
        |tx| async move {
            let step = async {
                for job in list_jobs_by_stage_without_logs(&tx, stage_id).await? {
                    settle_job_if_active(&tx, job.id, "skipped", None, None, None).await?;
                }
                if !settle_stage_if_active(&tx, stage_id, "skipped", None, None).await? {
                    return Ok(EmbeddedStageTransition::default());
                }
                let pipeline_status = try_update_pipeline(&tx, pipeline_id).await?;
                Ok(EmbeddedStageTransition {
                    stage_settled: true,
                    pipeline_status,
                })
            }
            .await;
            (tx, step)
        },
    )
    .await
}

/// Park a stage and its pipeline on the same gate, as one transition.
///
/// The gate is what the UI and the release routes read to decide there is
/// something to play or approve. A stage parked `manual` under a pipeline
/// still calling itself `running` advertises a gate on a run that looks busy,
/// and the pause is not retryable afterwards: the runner's next pass sees a
/// stage it has already moved.
///
/// `false`, and nothing written, when the runner is not to leave: the stage has a job
/// to run, because somebody has opened a gate since the runner was there, or none of
/// its jobs waits any more; or the stage has ended. Who opens a gate of a stage that is not
/// parked relies on this and brings no other runner.
pub async fn pause_embedded_stage_at_gate(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    gate_status: &str,
) -> Result<bool> {
    run_embedded_graph_transaction(
        db,
        pipeline_id,
        stage_id,
        "embedded stage pause",
        |tx| async move {
            let step = async {
                let statuses = statuses_in_stage(&tx, stage_id).await?;
                if statuses.iter().any(|(status, _)| status == "pending")
                    || !statuses.is_empty()
                        && statuses
                            .iter()
                            .all(|(status, _)| is_finished_pipeline_work(status))
                    || !settle_stage_if_active(&tx, stage_id, gate_status, None, None).await?
                {
                    return Ok(false);
                }
                settle_pipeline_if_active(&tx, pipeline_id, gate_status, None, None).await?;
                Ok(true)
            }
            .await;
            (tx, step)
        },
    )
    .await
}

/// Bring a freshly published graph to the state its own rows already imply.
///
/// `PipelineGraph::create` can publish work that is terminal on arrival — a
/// matrix leg its `if:` excluded lands `skipped`, and a stage all of whose jobs
/// did is finished before any runner sees it — so the graph needs a verdict no
/// job result will ever produce. That roll-up used to be a loop of pool-level
/// writes at the call site: every stage settled on its own connection and the
/// pipeline after all of them. A fault between two of those writes left
/// terminal stages under a pipeline still calling itself `pending`, and nothing
/// would come back for it: the request that published the graph had already
/// returned, and this roll-up is not a durable job anybody retries
/// (card_fff21eed27fe).
///
/// So it is one transaction, under the same lock order as every other graph
/// transition — the pipeline first, then its stages, by id — and it either
/// publishes the whole verdict or none of it. Locking every stage up front
/// rather than one at a time is what keeps the order total: `try_update_stage`
/// reaches sideways into the stages downstream of a failure to skip them, so a
/// lock taken as that walk arrives would be one this transaction had not
/// declared.
///
/// `Some(pipeline)` when that finished it: no runner will, so whoever published it
/// owes it what follows a finish.
pub async fn settle_initial_graph(
    db: &DatabaseConnection,
    pipeline_id: i64,
) -> Result<Option<pipeline::Model>> {
    const TRANSITION: &str = "initial graph roll-up";

    crate::contention::retry_transaction(TRANSITION, || async {
        let tx = db
            .begin()
            .await
            .context("db: begin initial graph roll-up transaction")?;

        let outcome = async {
            let before = lock_pipeline_for_transition(&tx, pipeline_id, TRANSITION).await?;
            let mut stages = list_stages_by_pipeline(&tx, pipeline_id).await?;
            stages.sort_by_key(|stage| stage.id);
            for stage in &stages {
                pipeline_stage::Entity::find_by_id(stage.id)
                    .lock_exclusive()
                    .one(&tx)
                    .await
                    .with_context(|| format!("db: lock pipeline stage for {TRANSITION}"))?
                    .ok_or_else(|| {
                        anyhow::anyhow!("pipeline stage {} not found for {TRANSITION}", stage.id)
                    })?;
            }
            for stage in &stages {
                try_update_stage(&tx, stage.id).await?;
            }
            let ended = try_update_pipeline(&tx, pipeline_id).await?.is_some()
                && is_active_pipeline_work(&before.status);
            if !ended {
                return Ok(None);
            }
            get_pipeline(&tx, pipeline_id).await
        }
        .await;

        match outcome {
            Ok(ended) => {
                tx.commit()
                    .await
                    .context("db: commit initial graph roll-up transaction")?;
                Ok(ended)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        transition = TRANSITION,
                        error = %format!("{rollback_error:#}"),
                        "the initial graph roll-up failed and its transaction could not be \
                         rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// [`try_pause_stage_at_manual`] as one transition, for the producer that has
/// no runner behind it.
///
/// The pool-level spelling settles the stage's gate on one connection and the
/// pipeline's on the next, and on the external-runner path that is the same
/// exposure as the roll-up beside it: the request publishing the graph is the
/// last thing that will touch it, so a fault between the two writes leaves a
/// stage advertising a gate under a pipeline still calling itself `pending`,
/// and no runner comes along to correct it (card_fff21eed27fe). Inside a
/// transaction the decision and both writes are one observation.
pub async fn pause_initial_stage_at_manual(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
) -> Result<bool> {
    run_embedded_graph_transaction(
        db,
        pipeline_id,
        stage_id,
        "initial manual gate",
        |tx| async move {
            let step = try_pause_stage_at_manual(&tx, stage_id).await;
            (tx, step)
        },
    )
    .await
}

/// The transaction shell the embedded-runner transitions share.
///
/// One lock order, one retry policy, one rollback log. Written once because
/// four copies of it are four chances for the next transition to lock the
/// stage before the pipeline and deadlock against the other three.
///
/// The body takes the transaction by value and hands it back with its verdict.
/// Lending it by reference instead would make the body's future generic over
/// that borrow, and a higher-ranked future cannot also carry the `Send` bound
/// the CI task spawn needs — the shape this shell exists to keep out of four
/// call sites.
async fn run_embedded_graph_transaction<T, F, Fut>(
    db: &DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
    transition: &'static str,
    body: F,
) -> Result<T>
where
    F: Fn(DatabaseTransaction) -> Fut,
    Fut: std::future::Future<Output = (DatabaseTransaction, Result<T>)>,
{
    crate::contention::retry_transaction(transition, || async {
        let tx = db
            .begin()
            .await
            .with_context(|| format!("db: begin {transition} transaction"))?;

        let locked = lock_graph_for_stage_transition(&tx, stage_id, pipeline_id, transition).await;
        let (tx, outcome) = match locked {
            Ok(_) => body(tx).await,
            Err(error) => (tx, Err(error)),
        };

        match outcome {
            Ok(value) => {
                tx.commit()
                    .await
                    .with_context(|| format!("db: commit {transition} transaction"))?;
                Ok(value)
            }
            Err(error) => {
                if let Err(rollback_error) = tx.rollback().await {
                    tracing::error!(
                        pipeline_id,
                        stage_id,
                        transition,
                        error = %format!("{rollback_error:#}"),
                        "embedded runner transition failed and its transaction could not be \
                         rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// Move a job to `running` and stamp its start, but only while it is still
/// active work.
///
/// A job taken straight from the queue, as the embedded runner takes it, begins
/// a new attempt here; one handed to an external runner began it when it was
/// claimed ([`assign_job`]).
///
/// Returns `false` when the job settled between assignment and start — telling
/// the runner to go ahead would put it to work on a pipeline the server has
/// already answered `canceled` for.
pub async fn start_job_if_active(
    db: &impl ConnectionTrait,
    id: i64,
    started_at: Option<chrono::NaiveDateTime>,
) -> Result<bool> {
    let handed_out = ["assigned", "running"];
    let start = |from: Condition| {
        let mut update = pipeline_job::Entity::update_many()
            .filter(pipeline_job::Column::Id.eq(id))
            .filter(from)
            .col_expr(pipeline_job::Column::Status, Expr::value("running"))
            .col_expr(
                pipeline_job::Column::UpdatedAt,
                Expr::value(chrono::Utc::now().naive_utc()),
            );
        if let Some(started_at) = started_at {
            update = update.col_expr(pipeline_job::Column::StartedAt, Expr::value(started_at));
        }
        update
    };
    let from_the_queue = start(
        Condition::all()
            .add(pipeline_job::Column::Status.is_in(ACTIVE_WORK_STATUSES))
            .add(pipeline_job::Column::Status.is_not_in(handed_out)),
    )
    .col_expr(
        pipeline_job::Column::Attempt,
        Expr::col(pipeline_job::Column::Attempt).add(1),
    )
    .col_expr(pipeline_job::Column::LiveLogNext, Expr::value(0_i64))
    .exec(db)
    .await
    .context("db: start a queued job")?;
    if from_the_queue.rows_affected > 0 {
        return Ok(true);
    }
    Ok(
        start(Condition::all().add(pipeline_job::Column::Status.is_in(handed_out)))
            .exec(db)
            .await
            .context("db: start job")?
            .rows_affected
            > 0,
    )
}

/// Stage-level twin of [`settle_job_if_active`].
pub async fn settle_stage_if_active(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    started_at: Option<chrono::NaiveDateTime>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<bool> {
    let mut update = pipeline_stage::Entity::update_many()
        .filter(pipeline_stage::Column::Id.eq(id))
        .filter(still_settleable(pipeline_stage::Column::Status, status))
        .col_expr(pipeline_stage::Column::Status, Expr::value(status));
    if let Some(started_at) = started_at {
        update = update.col_expr(pipeline_stage::Column::StartedAt, Expr::value(started_at));
    }
    if let Some(finished_at) = finished_at {
        update = update.col_expr(pipeline_stage::Column::FinishedAt, Expr::value(finished_at));
    }
    Ok(update
        .exec(db)
        .await
        .context("db: settle stage status")?
        .rows_affected
        > 0)
}

/// Pipeline-level twin of [`settle_job_if_active`].
pub async fn settle_pipeline_if_active(
    db: &impl ConnectionTrait,
    id: i64,
    status: &str,
    started_at: Option<chrono::NaiveDateTime>,
    finished_at: Option<chrono::NaiveDateTime>,
) -> Result<bool> {
    let mut update = pipeline::Entity::update_many()
        .filter(pipeline::Column::Id.eq(id))
        .filter(still_settleable(pipeline::Column::Status, status))
        .col_expr(pipeline::Column::Status, Expr::value(status));
    if let Some(started_at) = started_at {
        update = update.col_expr(pipeline::Column::StartedAt, Expr::value(started_at));
    }
    if let Some(finished_at) = finished_at {
        update = update.col_expr(pipeline::Column::FinishedAt, Expr::value(finished_at));
    }
    Ok(update
        .exec(db)
        .await
        .context("db: settle pipeline status")?
        .rows_affected
        > 0)
}

/// Resolve concurrency group template variables.
///
/// Supports `${{ ref }}` / `${{ branch }}` — the `.plombir-git-ci.yml` spelling —
/// plus the two Actions names that mean exactly the same thing. A workflow in
/// `.gitea/workflows/` has already had its full `${{ github.* }}` context
/// expanded by `gitea_actions::expand_concurrency_group`, so this pass is a
/// no-op for it; the aliases are here for the author of a native config who
/// writes the spelling they know from GitHub. Getting a group *wrong* is not a
/// cosmetic miss — an unexpanded template is a literal that every ref of the
/// repository shares — so `trigger_pipeline` refuses a group that still carries
/// an expression after this pass rather than serializing on it.
pub fn resolve_concurrency_group(template: &str, ref_name: &str) -> String {
    let branch = ref_name
        .strip_prefix("refs/heads/")
        .or_else(|| ref_name.strip_prefix("refs/tags/"))
        .unwrap_or(ref_name);
    template
        .replace("${{ ref }}", ref_name)
        .replace("${{ branch }}", branch)
        .replace("${{ github.ref }}", ref_name)
        .replace("${{ github.ref_name }}", branch)
}

/// One column, several readers — and for a while they disagreed about what
/// "finished" meant (card_39bf6a755499). These pin the definition rather than
/// any one caller's use of it.
#[cfg(test)]
mod terminal_status_tests {
    use super::*;
    use sea_orm::{ConnectOptions, Database, Statement};

    async fn setup() -> DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect to in-memory db");
        crate::run_migrations(&db).await.expect("run migrations");
        for statement in [
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'ci', 'ci@test.com', 'x', 0, 1, '2024-01-01', '2024-01-01')",
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'ci', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')",
        ] {
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                statement,
            ))
            .await
            .expect("seed row");
        }
        db
    }

    async fn stage_with_job(db: &DatabaseConnection, job_status: &str) -> (i64, i64) {
        let pipeline = create_pipeline(db, 1, "deadbeef", "refs/heads/main", "push", None)
            .await
            .expect("create pipeline");
        let stage = create_stage(db, pipeline.id, "test", 0)
            .await
            .expect("create stage");
        let job = create_job(
            db, stage.id, "test", "echo ok", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create job");
        update_job_result(db, job.id, job_status, None, None, None, None)
            .await
            .expect("settle job");
        (pipeline.id, stage.id)
    }

    /// `canceled` was terminal to three roll-up readers and unknown to the
    /// fourth, so a stage holding one waited for a job that was never coming
    /// back — and the pipeline, and every required check on the PR behind it.
    #[tokio::test]
    async fn a_stage_holding_a_canceled_job_is_finished_not_still_running() {
        let db = setup().await;
        let (_, stage_id) = stage_with_job(&db, "canceled").await;

        let outcome = outcome_of_stage(&db, stage_id)
            .await
            .expect("classify stage jobs");

        assert_eq!(
            outcome,
            Some("canceled"),
            "a canceled job is not work still in flight, and work somebody stopped is not a \
             success: rolling the stage up green would release the auto-merge the cancellation \
             existed to prevent"
        );
    }

    /// The verdict the roll-up actually writes, not just its inputs.
    #[tokio::test]
    async fn a_canceled_job_closes_its_stage_without_calling_it_a_success() {
        let db = setup().await;
        let (_, stage_id) = stage_with_job(&db, "canceled").await;

        let rolled_up = try_update_stage(&db, stage_id)
            .await
            .expect("roll the stage up");

        assert_eq!(rolled_up.as_deref(), Some("canceled"));
    }

    /// Whoever is told that a pipeline ended announces it, so one canceled as a whole
    /// is not told of again by what still reports.
    #[tokio::test]
    async fn a_canceled_pipeline_ends_once() {
        let db = setup().await;
        let (pipeline_id, stage_id) = stage_with_job(&db, "canceled").await;
        try_update_stage(&db, stage_id).await.expect("roll up");
        for ended in [Some("canceled"), None] {
            let status = try_update_pipeline(&db, pipeline_id)
                .await
                .expect("roll the pipeline up");
            assert_eq!(status.as_deref(), ended);
        }
    }

    #[test]
    fn a_failure_outweighs_a_cancellation_and_neither_is_a_success() {
        for (parts, outcome) in [
            (&["success", "skipped"][..], Some("success")),
            (&[], Some("success")),
            (&["success", "canceled", "skipped"], Some("canceled")),
            (&["canceled", "failed", "canceled"], Some("failed")),
            (&["failure", "canceled"], Some("failed")),
            (&["error"], Some("failed")),
            (&["failed", "running"], None),
            (&["canceled", "waiting_approval"], None),
        ] {
            assert_eq!(outcome_of(parts.iter().copied()), outcome, "{parts:?}");
        }
    }

    /// The complement is exactly the complement — a status the active list does
    /// not name is finished, and nothing is both.
    #[test]
    fn finished_is_the_complement_of_active() {
        for status in ACTIVE_WORK_STATUSES {
            assert!(is_active_pipeline_work(status));
            assert!(!is_finished_pipeline_work(status));
        }
        for status in [
            "success", "failure", "failed", "error", "skipped", "canceled",
        ] {
            assert!(is_finished_pipeline_work(status));
        }
    }
}
