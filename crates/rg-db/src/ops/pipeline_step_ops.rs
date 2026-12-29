//! The steps of a job that runs as steps.
//!
//! The rows are written by four hands that do not know about each other: the
//! trigger that publishes the graph (`pending`), the runner that runs the job
//! (`running`, then the outcome), a retry that runs it again (back to
//! `pending`) and whatever ends the job ([`end_open_steps`]). A runner's write
//! lands only while the job it belongs to is `running` — a step reported after
//! the job was canceled or reclaimed is a report about work nobody owns any
//! more.

use anyhow::{Context, Result};
use sea_orm::sea_query::{Expr, LockType, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbBackend, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, QuerySelect, Set,
};

use crate::entities::pipeline_job::Column;
use crate::entities::{pipeline_job, pipeline_job_step, pipeline_stage};

/// The statuses a step row can carry. `pending` and `running` are the
/// runner's progress; the rest are outcomes.
pub const STEP_STATUSES: [&str; 6] = [
    "pending",
    "running",
    "success",
    "failure",
    "skipped",
    "cancelled",
];

/// Write the job's steps — the JSON a runner executes, and one `pending` row
/// per step for the job page — in the graph's transaction.
pub async fn create_job_steps(
    db: &impl ConnectionTrait,
    job_id: i64,
    steps_json: &str,
    names: &[String],
) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::Steps, Expr::value(steps_json))
        .exec(db)
        .await
        .context("db: write job steps")?;
    if names.is_empty() {
        return Ok(());
    }
    pipeline_job_step::Entity::insert_many(names.iter().enumerate().map(|(index, name)| {
        pipeline_job_step::ActiveModel {
            job_id: Set(job_id),
            number: Set(i32::try_from(index + 1).unwrap_or(i32::MAX)),
            name: Set(name.clone()),
            status: Set("pending".to_string()),
            conclusion: Set(None),
            exit_code: Set(None),
            log: Set(None),
            started_at: Set(None),
            finished_at: Set(None),
            ..Default::default()
        }
    }))
    .exec(db)
    .await
    .context("db: create job step rows")?;
    Ok(())
}

/// Write a job's context — what it needs, what it outputs — with the graph.
pub async fn set_job_context(
    db: &impl ConnectionTrait,
    job_id: i64,
    context_json: &str,
) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(pipeline_job::Column::JobContext, Expr::value(context_json))
        .exec(db)
        .await
        .context("db: write job context")?;
    Ok(())
}

/// Record a job's resolved outputs, only while it runs: a job canceled or
/// reclaimed meanwhile has no say in what the jobs after it read.
pub async fn record_job_outputs(
    db: &impl ConnectionTrait,
    job_id: i64,
    outputs_json: &str,
) -> Result<bool> {
    record(db, this_job(job_id), Column::Outputs, outputs_json).await
}

/// [`record_job_outputs`] for an external runner: only while the job is still
/// the attempt `job` was read at.
pub async fn record_runner_job_outputs(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    outputs_json: &str,
) -> Result<bool> {
    let attempt = this_job(job.id).add(super::pipeline_ops::same_attempt(job));
    record(db, attempt, Column::Outputs, outputs_json).await
}

/// Record where the job says it deployed to, only while it runs.
pub async fn record_job_environment_url(
    db: &impl ConnectionTrait,
    job_id: i64,
    url: &str,
) -> Result<bool> {
    record(db, this_job(job_id), Column::EnvironmentUrl, url).await
}

/// [`record_job_environment_url`] for an external runner, as
/// [`record_runner_job_outputs`] is for the outputs.
pub async fn record_runner_job_environment_url(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    url: &str,
) -> Result<bool> {
    let attempt = this_job(job.id).add(super::pipeline_ops::same_attempt(job));
    record(db, attempt, Column::EnvironmentUrl, url).await
}

/// The most the jobs of one run may leave together, as on GitHub: a job that
/// needs them all is handed all of it.
const MAX_RUN_OUTPUTS: i64 = 50 * 1024 * 1024;

/// Why the outputs of `job`, `bytes` of them as they are stored, are not to be
/// kept; `None` when the run has room for them. Jobs that end at the same
/// moment may pass the limit by what they leave.
pub async fn run_outputs_refusal(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    bytes: usize,
) -> Result<Option<String>> {
    let Some(stage) = pipeline_stage::Entity::find_by_id(job.stage_id)
        .one(db)
        .await
        .context("db: find the stage of a job that left outputs")?
    else {
        return Ok(None);
    };
    let backend = db.get_database_backend();
    let left = Expr::col((pipeline_job::Entity, pipeline_job::Column::Outputs));
    let left = super::aggregate::bytes_of(backend, left);
    let kept = pipeline_job::Entity::find()
        .inner_join(pipeline_stage::Entity)
        .filter(pipeline_stage::Column::PipelineId.eq(stage.pipeline_id))
        .filter(pipeline_job::Column::Id.ne(job.id))
        .select_only()
        .column_as(super::aggregate::sum_i64_of(backend, left), "kept")
        .into_tuple::<Option<i64>>()
        .one(db)
        .await
        .context("db: sum the outputs of a run")?
        .flatten()
        .unwrap_or_default();
    let total = kept.saturating_add(i64::try_from(bytes).unwrap_or(i64::MAX));
    Ok((total > MAX_RUN_OUTPUTS).then(|| {
        const MIB: i64 = 1024 * 1024;
        format!(
            "[plombir-git-runner] the outputs of the jobs of this run come to {}.{} MiB with those \
             of this job, and may have at most {} MiB; this job's are not kept",
            total / MIB,
            total % MIB * 10 / MIB,
            MAX_RUN_OUTPUTS / MIB
        )
    }))
}

fn this_job(job_id: i64) -> Condition {
    Condition::all().add(pipeline_job::Column::Id.eq(job_id))
}

async fn record(
    db: &impl ConnectionTrait,
    job: Condition,
    column: Column,
    left: &str,
) -> Result<bool> {
    Ok(pipeline_job::Entity::update_many()
        .filter(job)
        .filter(pipeline_job::Column::Status.eq("running"))
        .col_expr(column, Expr::value(left))
        .exec(db)
        .await
        .context("db: record what a job left")?
        .rows_affected
        == 1)
}

/// One job a job needs, as its steps read it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeededJob {
    /// `success`, `failure`, `cancelled` or `skipped`.
    pub result: String,
    pub outputs: std::collections::BTreeMap<String, String>,
}

/// What each needed job of a pipeline left, by the alias the needing job's
/// expressions use (`needs` maps alias → job name in the pipeline).
///
/// A matrix job is every row named `<name> [<coordinates>]`: its result is a
/// failure if any variant failed, and its outputs are those of the variant
/// that finished last with success — GitHub's own rule — or, when none
/// succeeded, of the last that left any. A job that failed still says what its
/// steps had written, to the jobs that run after a failure.
pub async fn needs_context(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    needs: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, NeededJob>> {
    if needs.is_empty() {
        return Ok(Default::default());
    }
    let jobs = pipeline_jobs(db, pipeline_id).await?;
    let mut context = std::collections::BTreeMap::new();
    for (alias, name) in needs {
        let mut variants = job_rows(&jobs, name);
        // What a call left is not what one of its jobs did: whoever knows what
        // the called workflow says of its outputs puts them in.
        let is_a_call = variants
            .iter()
            .any(|job| job.name.as_bytes().get(name.len()) == Some(&b'/'));
        let left = outputs_of(db, if is_a_call { &[] } else { &variants }).await?;
        variants.sort_by_key(|job| job.finished_at);
        let result = job_result(&variants);
        let outputs = variants
            .iter()
            .rev()
            .find(|job| job.status == "success")
            .or_else(|| variants.iter().rev().find(|job| left.contains_key(&job.id)))
            .and_then(|job| left.get(&job.id))
            .map(|outputs| {
                serde_json::from_str::<std::collections::BTreeMap<String, String>>(outputs)
            })
            .transpose()
            .context("a needed job's stored outputs are not a JSON object")?
            .unwrap_or_default();
        context.insert(
            alias.clone(),
            NeededJob {
                result: result.to_string(),
                outputs,
            },
        );
    }
    Ok(context)
}

/// The result — as [`NeededJob::result`] spells it — of every job `needs`
/// names and every job those need in turn, by job name: what the status
/// functions of a job condition answer for. A job reached only through a
/// skipped one counts too, as on GitHub, where `failure()` is true when any
/// ancestor failed.
///
/// The edges are each job's own `needs:`, from the job context its row
/// carries; a job named by no row (not in this pipeline) contributes nothing.
pub async fn ancestor_results(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    needs: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, String>> {
    if needs.is_empty() {
        return Ok(Default::default());
    }
    let jobs = pipeline_jobs(db, pipeline_id).await?;
    let mut results = std::collections::BTreeMap::new();
    let mut queue = needs.values().cloned().collect::<Vec<_>>();
    while let Some(name) = queue.pop() {
        if results.contains_key(&name) {
            continue;
        }
        let rows = job_rows(&jobs, &name);
        if rows.is_empty() {
            continue;
        }
        results.insert(name, job_result(&rows).to_string());
        for row in rows {
            let Some(context) = row.job_context.as_deref() else {
                continue;
            };
            let context: serde_json::Value =
                serde_json::from_str(context).context("a job's stored job context is not JSON")?;
            if let Some(needed) = context.get("needs").and_then(|needs| needs.as_object()) {
                queue.extend(
                    needed
                        .values()
                        .filter_map(|name| name.as_str())
                        .map(str::to_owned),
                );
            }
        }
    }
    Ok(results)
}

/// What the jobs after a job read of its row. The log, the steps and the outputs
/// are not here: a pipeline has a thousand jobs, and each may have megabytes.
#[derive(Debug, FromQueryResult)]
struct JobRow {
    id: i64,
    name: String,
    status: String,
    allow_failure: bool,
    finished_at: Option<chrono::NaiveDateTime>,
    job_context: Option<String>,
}

/// The stored outputs of `rows`, by the job that left them.
async fn outputs_of(
    db: &impl ConnectionTrait,
    rows: &[&JobRow],
) -> Result<std::collections::HashMap<i64, String>> {
    Ok(pipeline_job::Entity::find()
        .filter(pipeline_job::Column::Id.is_in(rows.iter().map(|job| job.id)))
        .filter(pipeline_job::Column::Outputs.is_not_null())
        .select_only()
        .column(pipeline_job::Column::Id)
        .column(pipeline_job::Column::Outputs)
        .into_tuple::<(i64, String)>()
        .all(db)
        .await
        .context("db: read the outputs of a needed job")?
        .into_iter()
        .collect())
}

/// Every job row of one pipeline.
async fn pipeline_jobs(db: &impl ConnectionTrait, pipeline_id: i64) -> Result<Vec<JobRow>> {
    let stage_ids = pipeline_stage::Entity::find()
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .all(db)
        .await
        .context("db: list the pipeline's stages")?
        .into_iter()
        .map(|stage| stage.id)
        .collect::<Vec<_>>();
    pipeline_job::Entity::find()
        .filter(pipeline_job::Column::StageId.is_in(stage_ids))
        .select_only()
        .columns([
            pipeline_job::Column::Id,
            pipeline_job::Column::Name,
            pipeline_job::Column::Status,
            pipeline_job::Column::AllowFailure,
            pipeline_job::Column::FinishedAt,
            pipeline_job::Column::JobContext,
        ])
        .into_model::<JobRow>()
        .all(db)
        .await
        .context("db: list the pipeline's jobs")
}

/// The rows of the job `name`: itself, every variant `<name> [<coordinates>]` of
/// a matrix job, or every job `<name>/…` that a call of a reusable workflow
/// brought: the calling job has no row of its own.
fn job_rows<'a>(jobs: &'a [JobRow], name: &str) -> Vec<&'a JobRow> {
    let variant_prefix = format!("{name} [");
    let rows = jobs
        .iter()
        .filter(|job| job.name == name || job.name.starts_with(&variant_prefix))
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        return rows;
    }
    let brought = format!("{name}/");
    jobs.iter()
        .filter(|job| job.name.starts_with(&brought))
        .collect()
}

/// One job's result from its rows: a failure if any variant failed.
///
/// A variant that failed under `continue-on-error: true` did not fail the job:
/// its result is `success`, as on GitHub — it failed nothing else either, so a
/// `failure()` after it would announce a failure on a green pipeline.
fn job_result(rows: &[&JobRow]) -> &'static str {
    let failed = |job: &JobRow| {
        matches!(job.status.as_str(), "failed" | "failure" | "error") && !job.allow_failure
    };
    if rows.iter().any(|job| failed(job)) {
        "failure"
    } else if rows.iter().any(|job| job.status == "canceled") {
        "cancelled"
    } else if !rows.is_empty() && rows.iter().all(|job| job.status == "skipped") {
        "skipped"
    } else {
        "success"
    }
}

/// Put every step of a job back to `pending`, for the run that is about to
/// start: what the previous run of the same job reported is not this run's —
/// and neither are the outputs it left, or where it deployed to.
pub async fn reset_job_steps(db: &impl ConnectionTrait, job_id: i64) -> Result<()> {
    pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .col_expr(
            pipeline_job::Column::Outputs,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pipeline_job::Column::EnvironmentUrl,
            Expr::value(Option::<String>::None),
        )
        .exec(db)
        .await
        .context("db: clear the job's outputs")?;
    pipeline_job_step::Entity::update_many()
        .filter(pipeline_job_step::Column::JobId.eq(job_id))
        .col_expr(pipeline_job_step::Column::Status, Expr::value("pending"))
        .col_expr(
            pipeline_job_step::Column::Conclusion,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pipeline_job_step::Column::ExitCode,
            Expr::value(Option::<i32>::None),
        )
        .col_expr(
            pipeline_job_step::Column::Log,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pipeline_job_step::Column::StartedAt,
            Expr::value(Option::<chrono::NaiveDateTime>::None),
        )
        .col_expr(
            pipeline_job_step::Column::FinishedAt,
            Expr::value(Option::<chrono::NaiveDateTime>::None),
        )
        .exec(db)
        .await
        .context("db: reset job steps")?;
    super::artifact_ops::expire_by_job(db, job_id).await?;
    Ok(())
}

/// End the steps of `job_ids`, whose jobs ended `at` in this transaction: the
/// one a job was stopped in is `cancelled`, those it never got to are `skipped`.
/// No step of a finished job waits for anything. Neither has a conclusion, for
/// no runner reported one.
///
/// Rows a server before this one left open are shown as this would have written
/// them (`JobStepResponse::of` in `rg-http`), so nothing rewrites them.
pub(crate) async fn end_open_steps(
    db: &impl ConnectionTrait,
    job_ids: &[i64],
    at: chrono::NaiveDateTime,
) -> Result<()> {
    if job_ids.is_empty() {
        return Ok(());
    }
    let open = |status: &str| {
        pipeline_job_step::Entity::update_many()
            .filter(pipeline_job_step::Column::JobId.is_in(job_ids.iter().copied()))
            .filter(pipeline_job_step::Column::Status.eq(status))
    };
    open("running")
        .col_expr(pipeline_job_step::Column::Status, Expr::value("cancelled"))
        .col_expr(pipeline_job_step::Column::FinishedAt, Expr::value(at))
        .exec(db)
        .await
        .context("db: end the step a job was stopped in")?;
    open("pending")
        .col_expr(pipeline_job_step::Column::Status, Expr::value("skipped"))
        .exec(db)
        .await
        .context("db: skip the steps a job never got to")?;
    Ok(())
}

/// How one step ended, as a runner reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReport<'a> {
    pub number: i32,
    /// `running`, or one of the outcomes.
    pub status: &'a str,
    pub conclusion: Option<&'a str>,
    pub exit_code: Option<i32>,
    pub log: Option<&'a str>,
}

/// Record a runner's report of one step, only while its job is `running`.
///
/// `running` stamps `started_at`; an outcome stamps `finished_at`. The server
/// keeps the clock, so a runner on another machine cannot skew the durations
/// the job page shows. Returns whether a row moved.
///
/// The job's row is locked against its end: a report that crosses it waits, and
/// then finds the job no longer running. Without the lock it would open the step
/// again that [`end_open_steps`] has just ended.
pub async fn report_job_step(
    db: &impl ConnectionTrait,
    job_id: i64,
    report: &StepReport<'_>,
) -> Result<bool> {
    report_step(db, job_id, this_job(job_id), report).await
}

/// [`report_job_step`] for an external runner: only while the job is still the
/// attempt `job` was read at. The next attempt has the same steps, and what the
/// one before says about them is not about it.
pub async fn report_runner_job_step(
    db: &impl ConnectionTrait,
    job: &pipeline_job::Model,
    report: &StepReport<'_>,
) -> Result<bool> {
    let attempt = this_job(job.id).add(super::pipeline_ops::same_attempt(job));
    report_step(db, job.id, attempt, report).await
}

async fn report_step(
    db: &impl ConnectionTrait,
    job_id: i64,
    job: Condition,
    report: &StepReport<'_>,
) -> Result<bool> {
    let now = chrono::Utc::now().naive_utc();
    let mut running_job = Query::select()
        .column(pipeline_job::Column::Id)
        .from(pipeline_job::Entity)
        .cond_where(job)
        .and_where(pipeline_job::Column::Status.eq("running"))
        .to_owned();
    // MySQL locks what the subquery of an UPDATE reads by itself, and SQLite has
    // one writer.
    if db.get_database_backend() == DbBackend::Postgres {
        running_job.lock(LockType::Share);
    }
    let mut update = pipeline_job_step::Entity::update_many()
        .filter(pipeline_job_step::Column::JobId.eq(job_id))
        .filter(pipeline_job_step::Column::Number.eq(report.number))
        .filter(pipeline_job_step::Column::JobId.in_subquery(running_job))
        .col_expr(
            pipeline_job_step::Column::Status,
            Expr::value(report.status),
        );
    if report.status == "running" {
        update = update.col_expr(pipeline_job_step::Column::StartedAt, Expr::value(now));
    } else {
        update = update
            .col_expr(
                pipeline_job_step::Column::Conclusion,
                Expr::value(report.conclusion.map(str::to_string)),
            )
            .col_expr(
                pipeline_job_step::Column::ExitCode,
                Expr::value(report.exit_code),
            )
            .col_expr(
                pipeline_job_step::Column::Log,
                Expr::value(
                    report
                        .log
                        .map(|log| super::pipeline_ops::storable_output(log).into_owned()),
                ),
            )
            .col_expr(pipeline_job_step::Column::FinishedAt, Expr::value(now));
    }
    Ok(update
        .exec(db)
        .await
        .context("db: record a job step")?
        .rows_affected
        == 1)
}

/// One step as the job page lists it — everything but the log.
#[derive(Debug, Clone, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct StepSummary {
    pub job_id: i64,
    pub number: i32,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: Option<chrono::NaiveDateTime>,
    pub finished_at: Option<chrono::NaiveDateTime>,
    pub has_log: bool,
}

/// The steps of `job_ids`, in job and step order, without their logs.
pub async fn list_step_summaries(
    db: &impl ConnectionTrait,
    job_ids: &[i64],
) -> Result<Vec<StepSummary>> {
    if job_ids.is_empty() {
        return Ok(Vec::new());
    }
    pipeline_job_step::Entity::find()
        .select_only()
        .column(pipeline_job_step::Column::JobId)
        .column(pipeline_job_step::Column::Number)
        .column(pipeline_job_step::Column::Name)
        .column(pipeline_job_step::Column::Status)
        .column(pipeline_job_step::Column::Conclusion)
        .column(pipeline_job_step::Column::ExitCode)
        .column(pipeline_job_step::Column::StartedAt)
        .column(pipeline_job_step::Column::FinishedAt)
        .column_as(Expr::cust("log IS NOT NULL"), "has_log")
        .filter(pipeline_job_step::Column::JobId.is_in(job_ids.iter().copied()))
        .order_by_asc(pipeline_job_step::Column::JobId)
        .order_by_asc(pipeline_job_step::Column::Number)
        .into_model::<StepSummary>()
        .all(db)
        .await
        .context("db: list job steps")
}

/// One step of one job, log included.
pub async fn find_job_step(
    db: &impl ConnectionTrait,
    job_id: i64,
    number: i32,
) -> Result<Option<pipeline_job_step::Model>> {
    pipeline_job_step::Entity::find()
        .filter(pipeline_job_step::Column::JobId.eq(job_id))
        .filter(pipeline_job_step::Column::Number.eq(number))
        .one(db)
        .await
        .context("db: find job step")
}
