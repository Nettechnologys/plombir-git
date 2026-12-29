//! REST API handlers for CI/CD pipelines.

use anyhow::Context;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::agent_scope::TokenGrant;
use crate::api::ci_gates::{Asker, GateJob, Gates, JobGateResponse};
use crate::api::repo_access::{RepoRead, RepoWrite};
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::AppState;

// ── Response types ───────────────────────────────────────────────

#[derive(Serialize, utoipa::ToSchema)]
struct PipelineResponse {
    id: i64,
    repo_id: i64,
    commit_sha: String,
    ref_name: String,
    status: String,
    trigger_type: String,
    triggered_by: Option<i64>,
    /// The `run-name:` of the Actions workflow this run executes, rendered for
    /// the run (`Deploy staging`) — what to show the run under. Absent when no
    /// workflow it runs has one.
    run_name: Option<String>,
    /// The first line of the message of the commit the pipeline ran on — what
    /// the pipeline list shows a run under when it has no `run_name`. Absent
    /// when the repository no longer holds that commit (a force-push followed
    /// by garbage collection) or the commit could not be read.
    commit_message: Option<String>,
    /// The pipeline this one waits for: they share a `concurrency` group, which
    /// runs one at a time. Absent when it waits for none.
    waits_for: Option<i64>,
    started_at: Option<String>,
    finished_at: Option<String>,
    created_at: String,
    /// The pipeline on the repository's CI page in the web app, when the
    /// instance has an `external_url` to build it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    html_url: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct StageResponse {
    id: i64,
    pipeline_id: i64,
    name: String,
    stage_order: i32,
    status: String,
    started_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct JobSummaryResponse {
    id: i64,
    stage_id: i64,
    name: String,
    /// An Actions job's `jobs.<id>.name`, rendered for its matrix variant —
    /// what to show the job under beside `name`, which stays its id in the
    /// pipeline. Absent for a job the workflow gave no name.
    display_name: Option<String>,
    image: Option<String>,
    script: String,
    when_condition: String,
    if_condition: Option<String>,
    allow_failure: bool,
    timeout_seconds: Option<i64>,
    environment_id: Option<i64>,
    environment_name: Option<String>,
    /// Where the job says it deployed to: the `environment.url` of an Actions job,
    /// an http(s) address its workflow chose. Absent until its last step has ended.
    environment_url: Option<String>,
    status: String,
    exit_code: Option<i32>,
    has_log: bool,
    /// When the log of the job and those of its steps were deleted, because the
    /// repository keeps logs no longer than that. Absent for a job that has its log
    /// and for one that never had any.
    #[serde(skip_serializing_if = "Option::is_none")]
    log_removed_at: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
    /// The job's steps, in order, for a job that runs as steps; empty for a
    /// native job, whose `script` runs as one program. Read each step's own
    /// log through `.../steps/{number}/log`.
    steps: Vec<JobStepResponse>,
    /// The person the job waits for, and whether the caller is one. Absent for
    /// a job that waits for nobody.
    gate: Option<JobGateResponse>,
    /// The pipeline whose turn it is in the `concurrency` group of this job, which
    /// runs one at a time. Absent when the job waits for none; what its whole
    /// pipeline waits for is said there.
    waits_for: Option<i64>,
}

/// One step of a job, as the job page lists it.
#[derive(Serialize, utoipa::ToSchema)]
struct JobStepResponse {
    /// 1-based, in the order the workflow lists the steps.
    number: i32,
    name: String,
    /// `pending`, `running`, `success`, `failure`, `skipped` or `cancelled`.
    status: String,
    /// What the step counts as for the job: a failed step under
    /// `continue-on-error` concludes as `success`.
    conclusion: Option<String>,
    exit_code: Option<i32>,
    has_log: bool,
    started_at: Option<String>,
    finished_at: Option<String>,
}

impl JobStepResponse {
    /// The step as the job it belongs to now stands. A job ends its steps with
    /// itself; one that an older server ended left them `running` or `pending`,
    /// and they are shown as they would have ended: a finished job has no step
    /// that still might run.
    fn of(step: rg_db::ops::pipeline_step_ops::StepSummary, job: &JobSummaryResponse) -> Self {
        let mut finished_at = step.finished_at.map(|t| t.to_string());
        let mut status = step.status;
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
            match status.as_str() {
                "running" => {
                    status = "cancelled".to_string();
                    finished_at = finished_at.or_else(|| job.finished_at.clone());
                }
                "pending" => status = "skipped".to_string(),
                _ => {}
            }
        }
        Self {
            number: step.number,
            name: step.name,
            status,
            conclusion: step.conclusion,
            exit_code: step.exit_code,
            has_log: step.has_log,
            started_at: step.started_at.map(|t| t.to_string()),
            finished_at,
        }
    }
}

/// The steps of `jobs`, attached to each of them.
async fn attach_steps(
    db: &sea_orm::DatabaseConnection,
    jobs: &mut [JobSummaryResponse],
) -> Result<(), AppError> {
    let ids = jobs.iter().map(|job| job.id).collect::<Vec<_>>();
    let steps = rg_db::ops::pipeline_step_ops::list_step_summaries(db, &ids)
        .await
        .map_err(AppError::from)?;
    let mut by_job: std::collections::HashMap<
        i64,
        Vec<rg_db::ops::pipeline_step_ops::StepSummary>,
    > = std::collections::HashMap::new();
    for step in steps {
        by_job.entry(step.job_id).or_default().push(step);
    }
    for job in jobs {
        let steps = by_job.remove(&job.id).unwrap_or_default();
        job.steps = steps
            .into_iter()
            .map(|step| JobStepResponse::of(step, job))
            .collect();
    }
    Ok(())
}

/// Whether the caller may let each of `jobs` go on. Before the text of a
/// pipeline is hidden from a run: the decision reads it.
async fn attach_gates(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    pipeline: &rg_db::entities::pipeline::Model,
    headers: &HeaderMap,
    grant: Option<&TokenGrant>,
    jobs: &mut [JobSummaryResponse],
) -> Result<(), AppError> {
    let asker = Asker {
        actor_id: super::auth::extract_user_id(headers, &state.jwt_secret),
        grant,
    };
    let mut gates = Gates::new(state, repo, pipeline, asker);
    for job in jobs {
        job.gate = gates.answer(GateJob::from(&*job)).await?;
    }
    Ok(())
}

impl<'a> From<&'a JobSummaryResponse> for GateJob<'a> {
    fn from(job: &'a JobSummaryResponse) -> Self {
        Self {
            id: job.id,
            stage_id: job.stage_id,
            status: &job.status,
            when_condition: &job.when_condition,
            environment_id: job.environment_id,
        }
    }
}

impl From<rg_db::ops::pipeline_ops::PipelineJobSummary> for JobSummaryResponse {
    fn from(job: rg_db::ops::pipeline_ops::PipelineJobSummary) -> Self {
        Self {
            id: job.id,
            stage_id: job.stage_id,
            name: job.name,
            display_name: job.display_name,
            image: job.image,
            script: job.script,
            when_condition: job.when_condition,
            if_condition: job.if_condition,
            allow_failure: job.allow_failure,
            timeout_seconds: job.timeout_seconds,
            environment_id: job.environment_id,
            environment_name: job.environment_name,
            environment_url: job.environment_url,
            status: job.status,
            exit_code: job.exit_code,
            has_log: job.has_log,
            log_removed_at: job.log_removed_at.map(|t| t.to_string()),
            started_at: job.started_at.map(|t| t.to_string()),
            finished_at: job.finished_at.map(|t| t.to_string()),
            steps: Vec::new(),
            gate: None,
            waits_for: None,
        }
    }
}

/// What an agent run reads in place of the text of a pipeline it may not read
/// ([`rg_core::agent::trust::pipelines_hidden_from_run`], card_2a579d124e29).
fn hidden_from_run() -> String {
    rg_core::agent::trust::HIDDEN_FROM_RUN.to_string()
}

/// `text`, or the marker when it is there and the run may not read it.
fn hide(text: &mut Option<String>) {
    if text.is_some() {
        *text = Some(hidden_from_run());
    }
}

impl PipelineResponse {
    /// Every field of the pipeline a fork's workflow or commit chose, as a run
    /// that may not read them sees it; what the server decided stays.
    fn hide_from_run(&mut self) {
        hide(&mut self.run_name);
        hide(&mut self.commit_message);
    }
}

impl StageResponse {
    fn hide_from_run(&mut self) {
        self.name = hidden_from_run();
    }
}

impl JobSummaryResponse {
    /// The job and its steps as a run that may not read the pipeline sees
    /// them: names, script, image and conditions all come from the workflow
    /// file at the pull request's head.
    fn hide_from_run(&mut self) {
        self.name = hidden_from_run();
        hide(&mut self.display_name);
        hide(&mut self.image);
        self.script = hidden_from_run();
        self.when_condition = hidden_from_run();
        hide(&mut self.if_condition);
        hide(&mut self.environment_name);
        self.environment_url = None;
        for step in &mut self.steps {
            step.name = hidden_from_run();
        }
    }
}

/// Whether the request is an agent run's and `pipeline` is one whose text it
/// may not read.
async fn hidden_from_this_run(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    pipeline: &rg_db::entities::pipeline::Model,
) -> Result<bool, AppError> {
    Ok(
        !rg_core::agent::trust::pipelines_hidden_from_run(&state.db, repo, [pipeline])
            .await
            .map_err(AppError::from)?
            .is_empty(),
    )
}

#[derive(Serialize, utoipa::ToSchema)]
struct PipelineDetailResponse {
    pipeline: PipelineResponse,
    stages: Vec<StageWithJobsResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct StageWithJobsResponse {
    stage: StageResponse,
    jobs: Vec<JobSummaryResponse>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct JobLogQuery {
    /// Zero-based Unicode character offset within the stored text log.
    #[serde(default)]
    offset: Option<u64>,
    /// Maximum characters to return, capped at 262144.
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct JobLogResponse {
    content: String,
    offset: u64,
    next_offset: u64,
    total_length: u64,
    /// When the log was deleted for its age; `content` is empty then.
    #[serde(skip_serializing_if = "Option::is_none")]
    log_removed_at: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TriggerPipelineRequest {
    /// The ref to build: `refs/heads/…` / `refs/tags/…` verbatim, a bare name
    /// read as a branch. Absent or empty → the repository's default branch. Any
    /// other ref is answered like one that does not exist.
    ///
    /// The wire name is `ref`, which is what every client and every other
    /// trigger path in this codebase calls it. It used to be `ref_name` on the
    /// struct with no rename, so `serde` filled it with `None` for every request
    /// the web client sent and the handler silently built something else
    /// (`card_64804da48693`). `ref_name` stays accepted as an alias so a caller
    /// written against the old struct name is not broken by the fix.
    #[serde(rename = "ref", alias = "ref_name")]
    ref_name: Option<String>,

    /// Values for the selected `workflow_dispatch` schemas. The workflow owns
    /// type/default/required validation; the HTTP boundary keeps the REST/CLI
    /// convention in which dispatch input values are strings.
    #[serde(default)]
    inputs: std::collections::HashMap<String, String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WorkflowDispatchSchemaParams {
    /// The ref whose committed workflow forms should be shown. Absent or empty
    /// uses the repository default branch, exactly like the trigger endpoint.
    #[serde(rename = "ref", alias = "ref_name")]
    ref_name: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowDispatchSchemaResponse {
    pub ref_name: String,
    pub commit_sha: String,
    pub inputs: Vec<WorkflowDispatchInputResponse>,
    pub workflows: Vec<WorkflowDispatchWorkflowResponse>,
    /// The workflow files that name an event this server never emits.
    pub notes: Vec<WorkflowNoteResponse>,
}

/// Why a workflow file does not run for all the events it names.
#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowNoteResponse {
    pub path: String,
    pub reason: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowDispatchWorkflowResponse {
    pub path: String,
    pub name: String,
    pub inputs: Vec<WorkflowDispatchInputResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct WorkflowDispatchInputResponse {
    pub name: String,
    pub description: Option<String>,
    pub required: bool,
    #[serde(rename = "type")]
    pub input_type: String,
    pub default: Option<String>,
    pub options: Vec<String>,
}

impl From<rg_core::ci::WorkflowDispatchInput> for WorkflowDispatchInputResponse {
    fn from(input: rg_core::ci::WorkflowDispatchInput) -> Self {
        Self {
            name: input.name,
            description: input.description,
            required: input.required,
            input_type: input.input_type,
            default: input.default,
            options: input.options,
        }
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListPipelinesQuery {
    #[serde(flatten)]
    #[param(ignore)]
    pagination: PaginationParams,
}

// ── Handlers ─────────────────────────────────────────────────────

/// GET /api/v1/repos/:owner/:name/pipelines
/// List all pipelines for a repository.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ListPipelinesQuery,
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_pipelines(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    Path((owner, name)): Path<(String, String)>,
    Query(params): Query<ListPipelinesQuery>,
) -> impl IntoResponse {
    let pagination = params.pagination.clamp();
    let offset = pagination.offset();
    let limit = pagination.limit();

    match rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
        &state.db, repo.id, offset, limit,
    )
    .await
    {
        Ok((pipelines, total)) => {
            let hidden = match rg_core::agent::trust::pipelines_hidden_from_run(
                &state.db, &repo, &pipelines,
            )
            .await
            {
                Ok(hidden) => hidden,
                Err(error) => return AppError::from(error).into_response(),
            };
            let shas = pipelines.iter().map(|p| p.commit_sha.clone()).collect();
            let subjects = match commit_subjects(&state, &repo, &owner, &name, shas).await {
                Ok(subjects) => subjects,
                Err(error) => return error.into_response(),
            };
            let waits_for = match rg_db::ops::pipeline_concurrency_ops::waits_for(
                &state.db, &pipelines,
            )
            .await
            {
                Ok(waits_for) => waits_for,
                Err(error) => return AppError::from(error).into_response(),
            };
            let links = crate::html_url::Links::new(&state, &owner, &name);
            let resp: Vec<PipelineResponse> = pipelines
                .into_iter()
                .map(|p| {
                    let hide = hidden.contains(&p.id);
                    let mut pipeline = PipelineResponse {
                        html_url: links.pipeline(p.id),
                        commit_message: subjects.get(&p.commit_sha).cloned(),
                        waits_for: waits_for.get(&p.id).copied(),
                        id: p.id,
                        repo_id: p.repo_id,
                        commit_sha: p.commit_sha,
                        ref_name: p.ref_name,
                        status: p.status,
                        trigger_type: p.trigger_type,
                        triggered_by: p.triggered_by,
                        run_name: p.run_name,
                        started_at: p.started_at.map(|t| t.to_string()),
                        finished_at: p.finished_at.map(|t| t.to_string()),
                        created_at: p.created_at.to_string(),
                    };
                    if hide {
                        pipeline.hide_from_run();
                    }
                    pipeline
                })
                .collect();
            Json(PaginatedResponse::new(resp, &pagination, total as u64)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/pipelines/workflow-dispatch
/// Return the manual-run input forms committed on the selected ref.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines/workflow-dispatch",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        WorkflowDispatchSchemaParams,
    ),
    responses(
        (status = 200, description = "Validated workflow_dispatch forms", body = WorkflowDispatchSchemaResponse),
        (status = 400, description = "Unknown ref or invalid committed workflow", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 500, description = "Repository storage or CI engine failure", body = serde_json::Value),
    ),
)]
pub async fn get_workflow_dispatch_schema(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    RepoRead { repo }: RepoRead,
    Query(params): Query<WorkflowDispatchSchemaParams>,
) -> impl IntoResponse {
    let owner_display = match resolve_repo_storage_owner(&state, &repo, &owner).await {
        Ok(owner) => owner,
        Err(error) => return error.into_response(),
    };
    let repo_path = state.repo_root.join(format!("{owner_display}/{name}.git"));
    if let Err(error) = crate::error::ensure_repository_storage(&repo_path) {
        return AppError::from(error).into_response();
    }

    let ref_name = canonical_pipeline_ref(params.ref_name.as_deref(), &repo.default_branch);
    let commit_sha = match resolve_named_ref(&repo_path, &ref_name).await {
        Ok(Some(sha)) => sha,
        Ok(None) => {
            return AppError::bad_request(format!("cannot resolve commit SHA for ref {ref_name}"))
                .into_response();
        }
        Err(error) => return AppError::from(error).into_response(),
    };
    // Every workflow at the commit is read and parsed — up to the workflow
    // byte ceiling, chosen by whoever pushed it — so the schema is built on a
    // blocking thread, not on the worker serving this request
    // (card_57ccfa9fdde3).
    let engine = state.ci_engine.clone();
    let schema_commit = commit_sha.clone();
    let schema = match tokio::task::spawn_blocking(move || {
        engine.workflow_dispatch_schema(rg_core::ci::WorkflowDispatchSchemaQuery {
            repo_path: &repo_path,
            commit_sha: &schema_commit,
        })
    })
    .await
    .context("building the manual-run form did not complete")
    {
        Ok(Ok(workflows)) => workflows,
        Ok(Err(error)) | Err(error) => return AppError::from(error).into_response(),
    };
    let workflows = schema
        .workflows
        .into_iter()
        .map(|workflow| WorkflowDispatchWorkflowResponse {
            path: workflow.path,
            name: workflow.name,
            inputs: workflow
                .inputs
                .into_iter()
                .map(WorkflowDispatchInputResponse::from)
                .collect(),
        })
        .collect();
    let inputs = schema
        .inputs
        .into_iter()
        .map(WorkflowDispatchInputResponse::from)
        .collect();
    let notes = schema.notes.into_iter().map(|note| WorkflowNoteResponse {
        path: note.path,
        reason: note.reason,
    });

    Json(WorkflowDispatchSchemaResponse {
        ref_name,
        commit_sha,
        inputs,
        workflows,
        notes: notes.collect(),
    })
    .into_response()
}

/// GET /api/v1/repos/:owner/:name/pipelines/:id
/// Get pipeline detail with stages and jobs.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines/{id}",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Pipeline stages and job metadata, without log bodies", body = PipelineDetailResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_pipeline(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };

    let hide = match hidden_from_this_run(&state, &repo, &pipeline).await {
        Ok(hide) => hide,
        Err(error) => return error.into_response(),
    };

    let stages = match rg_db::ops::pipeline_ops::list_stages_by_pipeline(&state.db, id).await {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };

    let stage_ids: Vec<i64> = stages.iter().map(|stage| stage.id).collect();
    let jobs = match rg_db::ops::pipeline_ops::list_job_summaries_by_stage_ids(
        &state.db, &stage_ids,
    )
    .await
    {
        Ok(jobs) => jobs,
        Err(e) => return AppError::from(e).into_response(),
    };
    let mut jobs = jobs
        .into_iter()
        .map(JobSummaryResponse::from)
        .collect::<Vec<_>>();
    if let Err(error) = attach_steps(&state.db, &mut jobs).await {
        return error.into_response();
    }
    if let Err(error) = attach_what_they_wait_for(&state.db, &mut jobs).await {
        return error.into_response();
    }
    let grant = grant.as_ref().map(|Extension(grant)| grant);
    if let Err(error) = attach_gates(&state, &repo, &pipeline, &headers, grant, &mut jobs).await {
        return error.into_response();
    }
    // An older server stored a pipeline that ran nothing as a success, and a merge is
    // refused on it like on one stored as skipped.
    let nothing_ran = !jobs.is_empty() && jobs.iter().all(|job| job.status == "skipped");
    let status = if nothing_ran && pipeline.status == "success" {
        "skipped".to_string()
    } else {
        pipeline.status.clone()
    };
    let mut jobs_by_stage: std::collections::HashMap<i64, Vec<JobSummaryResponse>> =
        std::collections::HashMap::new();
    for mut job in jobs {
        if hide {
            job.hide_from_run();
        }
        jobs_by_stage.entry(job.stage_id).or_default().push(job);
    }
    let mut stages_with_jobs: Vec<StageWithJobsResponse> = Vec::with_capacity(stages.len());
    for stage in stages {
        let jobs = jobs_by_stage.remove(&stage.id).unwrap_or_default();
        // A stage none of whose jobs ran failed nothing, and passed nothing.
        let nothing_ran = !jobs.is_empty() && jobs.iter().all(|job| job.status == "skipped");
        let mut stage = StageResponse {
            id: stage.id,
            pipeline_id: stage.pipeline_id,
            name: stage.name,
            stage_order: stage.stage_order,
            status: if nothing_ran && stage.status == "success" {
                "skipped".to_string()
            } else {
                stage.status
            },
            started_at: stage.started_at.map(|t| t.to_string()),
            finished_at: stage.finished_at.map(|t| t.to_string()),
        };
        if hide {
            stage.hide_from_run();
        }
        stages_with_jobs.push(StageWithJobsResponse { stage, jobs });
    }

    let commit_message = match commit_subjects(
        &state,
        &repo,
        &owner,
        &name,
        vec![pipeline.commit_sha.clone()],
    )
    .await
    {
        Ok(mut subjects) => subjects.remove(&pipeline.commit_sha),
        Err(error) => return error.into_response(),
    };

    let waits_for = match rg_db::ops::pipeline_concurrency_ops::waits_for(
        &state.db,
        std::slice::from_ref(&pipeline),
    )
    .await
    {
        Ok(waits_for) => waits_for.get(&pipeline.id).copied(),
        Err(error) => return AppError::from(error).into_response(),
    };

    let mut resp = PipelineDetailResponse {
        pipeline: PipelineResponse {
            html_url: crate::html_url::Links::new(&state, &owner, &name).pipeline(pipeline.id),
            commit_message,
            waits_for,
            id: pipeline.id,
            repo_id: pipeline.repo_id,
            commit_sha: pipeline.commit_sha,
            ref_name: pipeline.ref_name,
            status,
            trigger_type: pipeline.trigger_type,
            triggered_by: pipeline.triggered_by,
            run_name: pipeline.run_name,
            started_at: pipeline.started_at.map(|t| t.to_string()),
            finished_at: pipeline.finished_at.map(|t| t.to_string()),
            created_at: pipeline.created_at.to_string(),
        },
        stages: stages_with_jobs,
    };
    if hide {
        resp.pipeline.hide_from_run();
    }

    Json(resp).into_response()
}

/// Say of each job that waits for a concurrency group of its own whom it waits for.
async fn attach_what_they_wait_for(
    db: &rg_db::DatabaseConnection,
    jobs: &mut [JobSummaryResponse],
) -> Result<(), AppError> {
    let pending = jobs.iter().filter(|job| job.status == "pending");
    let pending: Vec<i64> = pending.map(|job| job.id).collect();
    if pending.is_empty() {
        return Ok(());
    }
    let waits_for = rg_db::ops::pipeline_concurrency_ops::jobs_wait_for(db, pending).await?;
    for job in jobs {
        job.waits_for = waits_for.get(&job.id).copied();
    }
    Ok(())
}

/// GET /api/v1/repos/:owner/:name/pipelines/:id/jobs/:job_id
/// Get job metadata. Read the log through the bounded `/log` endpoint.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
        ("job_id" = i64, Path, description = "job_id"),
    ),
    responses(
        (status = 200, description = "Job metadata, without the log body", body = JobSummaryResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_job(
    State(state): State<AppState>,
    Path((_, _, pipeline_id, job_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, pipeline_id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };

    match rg_db::ops::pipeline_ops::get_job_summary(&state.db, job_id).await {
        Ok(Some(j)) => {
            let belongs = match job_belongs_to_pipeline(&state.db, pipeline.id, j.stage_id).await {
                Ok(belongs) => belongs,
                Err(error) => return error.into_response(),
            };
            if !belongs {
                return AppError::not_found("job not found").into_response();
            }
            let mut job = [JobSummaryResponse::from(j)];
            if let Err(error) = attach_steps(&state.db, &mut job).await {
                return error.into_response();
            }
            if let Err(error) = attach_what_they_wait_for(&state.db, &mut job).await {
                return error.into_response();
            }
            let grant = grant.as_ref().map(|Extension(grant)| grant);
            if let Err(error) =
                attach_gates(&state, &repo, &pipeline, &headers, grant, &mut job).await
            {
                return error.into_response();
            }
            let [mut job] = job;
            match hidden_from_this_run(&state, &repo, &pipeline).await {
                Ok(true) => job.hide_from_run(),
                Ok(false) => {}
                Err(error) => return error.into_response(),
            }
            Json(job).into_response()
        }
        Ok(None) => AppError::not_found("job not found").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Read a bounded slice of a job's text log. Offsets count Unicode characters.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/log",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "pipeline id"),
        ("job_id" = i64, Path, description = "job id"),
        JobLogQuery,
    ),
    responses(
        (status = 200, description = "Bounded text log slice", body = JobLogResponse),
        (status = 400, description = "Invalid offset or limit", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "Pipeline or job not found", body = serde_json::Value),
    ),
)]
pub async fn get_job_log(
    State(state): State<AppState>,
    Path((_, _, pipeline_id, job_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo }: RepoRead,
    Query(params): Query<JobLogQuery>,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, pipeline_id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };
    let offset = params.offset.unwrap_or(0);
    let limit = params.limit.unwrap_or(262_144);
    if offset >= i64::MAX as u64 || limit == 0 {
        return AppError::bad_request("invalid log offset or limit").into_response();
    }
    let slice = match rg_db::ops::pipeline_ops::get_job_log_slice(
        &state.db,
        job_id,
        offset as i64,
        limit.min(262_144) as i64,
    )
    .await
    {
        Ok(Some(slice)) => slice,
        Ok(None) => return AppError::not_found("job not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    match job_belongs_to_pipeline(&state.db, pipeline.id, slice.stage_id).await {
        Ok(true) => {}
        Ok(false) => return AppError::not_found("job not found").into_response(),
        Err(error) => return error.into_response(),
    }
    let content = slice.content.unwrap_or_default();
    Json(JobLogResponse {
        next_offset: offset + content.chars().count() as u64,
        offset,
        total_length: slice.total_length.unwrap_or(0) as u64,
        log_removed_at: slice.log_removed_at.map(|t| t.to_string()),
        content,
    })
    .into_response()
}

#[derive(Serialize, utoipa::ToSchema)]
struct JobStepLogResponse {
    number: i32,
    status: String,
    /// The step's own log, masked like the job's; empty until the step ends.
    content: String,
    /// When the logs of the job and its steps were deleted for their age.
    #[serde(skip_serializing_if = "Option::is_none")]
    log_removed_at: Option<String>,
}

/// The log of one step of a job that runs as steps.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/steps/{number}/log",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "pipeline id"),
        ("job_id" = i64, Path, description = "job id"),
        ("number" = i32, Path, description = "step number, from 1"),
    ),
    responses(
        (status = 200, description = "The step's log", body = JobStepLogResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "Pipeline, job or step not found", body = serde_json::Value),
    ),
)]
pub async fn get_job_step_log(
    State(state): State<AppState>,
    Path((_, _, pipeline_id, job_id, number)): Path<(String, String, i64, i64, i32)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, pipeline_id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };
    let job = match rg_db::ops::pipeline_ops::get_job_summary(&state.db, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return AppError::not_found("job not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    match job_belongs_to_pipeline(&state.db, pipeline.id, job.stage_id).await {
        Ok(true) => {}
        Ok(false) => return AppError::not_found("job not found").into_response(),
        Err(error) => return error.into_response(),
    }
    match rg_db::ops::pipeline_step_ops::find_job_step(&state.db, job_id, number).await {
        Ok(Some(step)) => Json(JobStepLogResponse {
            number: step.number,
            status: step.status,
            content: step.log.unwrap_or_default(),
            log_removed_at: job.log_removed_at.map(|t| t.to_string()),
        })
        .into_response(),
        Ok(None) => AppError::not_found("step not found").into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// POST /api/v1/repos/:owner/:name/pipelines/:id/jobs/:job_id/play
/// Release a manual job and resume its persisted pipeline.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/play",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "pipeline id"),
        ("job_id" = i64, Path, description = "manual job id"),
    ),
    responses(
        (status = 200, description = "Manual job released", body = serde_json::Value),
        (status = 409, description = "Job is not awaiting manual action, its stage has not been reached, or it runs code from outside whose CI nobody approved", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn play_job(
    State(state): State<AppState>,
    Path((_, _, pipeline_id, job_id)): Path<(String, String, i64, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, pipeline_id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };
    let job = match rg_db::ops::pipeline_ops::get_job(&state.db, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return AppError::not_found("job not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    let belongs = match job_belongs_to_pipeline(&state.db, pipeline_id, job.stage_id).await {
        Ok(belongs) => belongs,
        Err(error) => return error.into_response(),
    };
    if !belongs {
        return AppError::not_found("job not found").into_response();
    }
    let asker = Asker {
        actor_id: Some(actor_id),
        grant: grant.as_ref().map(|Extension(grant)| grant),
    };
    if let Err(closed) = Gates::new(&state, &repo, &pipeline, asker)
        .play(GateJob::from(&job))
        .await
    {
        return AppError::from(closed).into_response();
    }
    let released = match rg_db::ops::pipeline_ops::play_manual_job_and_resume_pipeline_chain(
        &state.db,
        pipeline_id,
        job.stage_id,
        job.id,
    )
    .await
    {
        Ok(released) => released,
        Err(error) => return crate::api::ci_gates::not_released(error).into_response(),
    };
    if !released {
        // Losing this race is the textbook `Conflict`: a double click, a retry
        // after a timeout whose first attempt actually landed, or Play on two
        // jobs of the stage at once.
        return AppError::conflict("the pipeline no longer waits for this job").into_response();
    }
    if let Err(error) = state
        .ci_engine
        .resume_pipeline(rg_core::ci::ResumePipelineParams {
            db: &state.db,
            repo_root: &state.repo_root,
            repo_id: repo.id,
            pipeline_id,
            docker_enabled: state.docker_enabled,
            external_runners: state.external_runners,
            allow_host_runner: state.allow_host_runner,
            jwt_secret: Some(&state.jwt_secret),
            encryption_key: Some(&state.encryption_key),
            external_url: state.external_url.as_deref(),
        })
        .await
    {
        return AppError::from(error).into_response();
    }

    Json(serde_json::json!({
        "id": job_id,
        "pipeline_id": pipeline_id,
        "status": "pending"
    }))
    .into_response()
}

/// Refuse to build code from outside the repository before somebody approved
/// this commit on its pull request. Asked wherever a person starts a pipeline:
/// the caller's own rights are not that approval. A job that waits in one is
/// asked about in [`Gates`].
async fn refuse_held_code(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    ref_name: &str,
    commit_sha: &str,
) -> Result<(), AppError> {
    use rg_core::pull_request::external_head;

    if external_head::is_held(&state.db, repo, ref_name, commit_sha).await? {
        return Err(AppError::conflict(external_head::HELD));
    }
    Ok(())
}

/// POST /api/v1/repos/:owner/:name/pipelines
/// Manually trigger a pipeline.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pipelines",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body = TriggerPipelineRequest,
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "The selected ref disappeared while the pipeline was being created, or holds imported code or an agent's, whose CI nobody approved", body = serde_json::Value),
    ),
)]
pub async fn trigger_pipeline(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    Json(body): Json<TriggerPipelineRequest>,
) -> impl IntoResponse {
    // A map the pipeline row cannot keep is the caller's to shrink; refuse it
    // before resolving refs or reading workflows (card_2a0f4ba3b59d).
    if let Err(e) = rg_core::ci::validate_dispatch_inputs_size(&body.inputs) {
        return AppError::from(e).into_response();
    }

    let owner_display = match resolve_repo_storage_owner(&state, &repo, &owner).await {
        Ok(owner) => owner,
        Err(e) => return e.into_response(),
    };

    let repo_path = {
        // H-02: Validate owner/name before constructing repository path
        if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
            return AppError::bad_request(e.to_string()).into_response();
        }
        if let Err(e) = rg_core::platform::validate_repo_path(&name) {
            return AppError::bad_request(e.to_string()).into_response();
        }
        state
            .repo_root
            .join(format!("{}/{}.git", owner_display, name))
    };
    if let Err(e) = crate::error::ensure_repository_storage(&repo_path) {
        return AppError::from(e).into_response();
    }

    // The ref to build. A literal `refs/heads/main` used to stand in for
    // "nothing was asked for", so a repository whose default branch is
    // `develop` answered `400` about a branch its caller never named — while
    // the branch it should have used was sitting in the row the gate had
    // already read.
    let ref_name = canonical_pipeline_ref(body.ref_name.as_deref(), &repo.default_branch);
    if let Err(error) = rg_core::text_limits::check(
        "the full name of the ref",
        &ref_name,
        rg_core::text_limits::MAX_LINE_CHARS,
    ) {
        return AppError::from(error).into_response();
    }
    let commit_sha = match resolve_named_ref(&repo_path, &ref_name).await {
        Ok(Some(sha)) => sha,
        Ok(None) => {
            // Naming the ref is the whole point: the caller has to be able to
            // tell "the branch I asked for is gone" from "the default branch
            // this repository records does not exist".
            return AppError::bad_request(format!("cannot resolve commit SHA for ref {ref_name}"))
                .into_response();
        }
        Err(e) => return AppError::from(e).into_response(),
    };
    if let Err(held) = refuse_held_code(&state, &repo, &ref_name, &commit_sha).await {
        return held.into_response();
    }

    // Check if CI config exists. The wording lives in `rg_core::ci` next to the
    // gate itself: this used to say `no .plombir-git-ci.yml found`, which lied to
    // every repository driving CI from `.gitea/workflows/`.
    let has_ci_config = match state
        .ci_engine
        .has_ci_config_checked_async(&repo_path, &commit_sha)
        .await
    {
        Ok(present) => present,
        Err(error) => {
            tracing::warn!(
                repo = %repo_path.display(),
                "CI gate: cannot open repository, treating the commit as having no CI config: {error:#}"
            );
            false
        }
    };
    if !has_ci_config {
        return AppError::bad_request(rg_core::ci::NO_CI_CONFIG_MESSAGE).into_response();
    }

    match state
        .ci_engine
        .trigger_pipeline(rg_core::ci::TriggerPipelineParams {
            by_hand: true,
            db: &state.db,
            repo_root: &state.repo_root,
            repo_path: &repo_path,
            repo_id: repo.id,
            commit_sha: &commit_sha,
            ref_name: &ref_name,
            // The event a workflow can actually declare. See
            // `rg_core::ci::WORKFLOW_DISPATCH_EVENT`.
            trigger_type: rg_core::ci::WORKFLOW_DISPATCH_EVENT,
            event_action: None,
            base_branch: None,
            head_branch: None,
            // A manual run has no previous revision of its own; a `paths:`
            // filter falls back to the diff of the commit it is asked to build.
            previous_sha: None,
            inputs: Some(&body.inputs),
            triggered_by: Some(actor_id),
            docker_enabled: state.docker_enabled,
            external_runners: state.external_runners,
            allow_host_runner: state.allow_host_runner,
            jwt_secret: Some(&state.jwt_secret),
            encryption_key: Some(&state.encryption_key),
            external_url: state.external_url.as_deref(),
            schedule: None,
        })
        .await
    {
        Ok(pipeline_id) => {
            if let Err(error) = reconcile_published_pipeline_ref(
                &state.db,
                repo.id,
                &repo_path,
                rg_core::ci::WORKFLOW_DISPATCH_EVENT,
                &ref_name,
                pipeline_id,
            )
            .await
            {
                return error.into_response();
            }
            let status = match status_of_published(&state.db, pipeline_id).await {
                Ok(status) => status,
                Err(error) => return error.into_response(),
            };

            let html_url = crate::html_url::Links::new(&state, &owner, &name).pipeline(pipeline_id);
            (
                StatusCode::CREATED,
                Json(crate::html_url::with_html_url(
                    serde_json::json!({
                        "id": pipeline_id,
                        "status": status,
                        "commit_sha": commit_sha,
                        "ref_name": ref_name,
                    }),
                    html_url,
                )),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// POST /api/v1/repos/:owner/:name/pipelines/:id/retry
/// Retry a failed pipeline.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pipelines/{id}/retry",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "The pipeline ref no longer exists, or holds imported code or an agent's, whose CI nobody approved; or the entry names what a push did not start and has no commit", body = serde_json::Value),
    ),
)]
pub async fn retry_pipeline(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };
    // An agent run is started by an assignment, after the checks of ADR-0001
    // D6; rebuilding its pipeline from the row would skip every one of them,
    // and there is no workflow for a retry to re-read either.
    if pipeline.trigger_type == rg_core::ci::AGENT_RUN_EVENT {
        return AppError::conflict(
            "an agent run is not retried as a pipeline; assign the issue to the bot again",
        )
        .into_response();
    }
    if pipeline.commit_sha == rg_core::ci::NO_COMMIT {
        return AppError::conflict(
            "this entry names what a push did not start and has no commit to run",
        )
        .into_response();
    }

    let owner_display = match resolve_repo_storage_owner(&state, &repo, &owner).await {
        Ok(owner) => owner,
        Err(e) => return e.into_response(),
    };

    let repo_path = {
        // H-02: Validate owner/name before constructing repository path
        if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
            return AppError::bad_request(e.to_string()).into_response();
        }
        if let Err(e) = rg_core::platform::validate_repo_path(&name) {
            return AppError::bad_request(e.to_string()).into_response();
        }
        state
            .repo_root
            .join(format!("{}/{}.git", owner_display, name))
    };
    if let Err(e) = crate::error::ensure_repository_storage(&repo_path) {
        return AppError::from(e).into_response();
    }

    // Retry deliberately keeps the original commit even when a live branch
    // has advanced. Existence is the lifecycle question here; equality would
    // silently change reruns into builds of the branch's new head.
    match gone_pipeline_ref(
        &state.db,
        repo.id,
        &repo_path,
        &pipeline.trigger_type,
        &pipeline.ref_name,
    )
    .await
    {
        Ok(None) => {}
        Ok(Some(gone)) => return gone.into_response(),
        Err(error) => return AppError::from(error).into_response(),
    }

    // The approval given for it then may have been withdrawn, or the branch
    // may only now be known to hold somebody else's code.
    if let Err(held) =
        refuse_held_code(&state, &repo, &pipeline.ref_name, &pipeline.commit_sha).await
    {
        return held.into_response();
    }

    // The same run again means the same inputs again. They are read back from
    // the pipeline row rather than reconstructed from the jobs it produced: a
    // job carries normalized `INPUT_*` environment names, and a reusable child
    // job may have overwritten any of them with its own `workflow_call` input
    // of the same name (card_24f475c09a17).
    let dispatch_inputs = match stored_dispatch_inputs(&pipeline) {
        Ok(inputs) => inputs,
        Err(error) => return error.into_response(),
    };
    let stored_action = match stored_event_action(&state.db, pipeline.id).await {
        Ok(action) => action,
        Err(error) => return AppError::from(error).into_response(),
    };

    match state
        .ci_engine
        .trigger_pipeline(rg_core::ci::TriggerPipelineParams {
            by_hand: true,
            db: &state.db,
            repo_root: &state.repo_root,
            repo_path: &repo_path,
            repo_id: pipeline.repo_id,
            commit_sha: &pipeline.commit_sha,
            ref_name: &pipeline.ref_name,
            // A retry runs the pipeline again, so it runs under the event that
            // produced it — `"retry"` was a name no `on:` clause can carry, and
            // it reached the matcher, which answered "nothing is triggered by
            // this" for every repository on `.gitea/workflows/`. The column
            // therefore no longer distinguishes a rerun from the original; if
            // that distinction is wanted it needs a field of its own rather
            // than the event name (card_e87a1b6f9633).
            trigger_type: &pipeline.trigger_type,
            event_action: stored_action.as_deref(),
            // The rest of the run's provenance, read back off the same row for
            // the same reason (card_74d58ec3ac1e). Both used to be `None` here,
            // which is not "this run had none" but "ask the repository as it
            // stands today": the matcher then filters a retried pull request
            // against the *default* branch — so a PR into `develop` selects no
            // workflow and the retry falls through to `.plombir-git-ci.yml`, a
            // different graph under the same `201` — and a `paths:` filter
            // diffs against the commit's first parent instead of the range the
            // push actually covered. A row written before the columns existed
            // reads `None` and keeps exactly that older behaviour, rather than
            // being replayed against a branch nobody recorded.
            previous_sha: pipeline.previous_sha.as_deref(),
            base_branch: pipeline.base_branch.as_deref(),
            head_branch: pipeline.head_branch.as_deref(),
            inputs: dispatch_inputs.as_ref(),
            triggered_by: Some(actor_id),
            docker_enabled: state.docker_enabled,
            external_runners: state.external_runners,
            allow_host_runner: state.allow_host_runner,
            jwt_secret: Some(&state.jwt_secret),
            encryption_key: Some(&state.encryption_key),
            external_url: state.external_url.as_deref(),
            // A scheduled run is replayed for the same cron entry of the same
            // file: `schedule` on its own names no workflow at all.
            schedule: pipeline
                .schedule_workflow
                .as_deref()
                .zip(pipeline.schedule_cron.as_deref())
                .map(|(workflow, cron)| rg_core::ci::ScheduledRun { workflow, cron }),
        })
        .await
    {
        Ok(new_id) => {
            if let Err(error) = reconcile_published_pipeline_ref(
                &state.db,
                repo.id,
                &repo_path,
                &pipeline.trigger_type,
                &pipeline.ref_name,
                new_id,
            )
            .await
            {
                return error.into_response();
            }
            let status = match status_of_published(&state.db, new_id).await {
                Ok(status) => status,
                Err(error) => return error.into_response(),
            };

            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": new_id,
                    "status": status,
                    "original_pipeline_id": id,
                })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// POST /api/v1/repos/:owner/:name/pipelines/:id/cancel
/// Cancel a running pipeline.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pipelines/{id}/cancel",
    tag = "CI/CD",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "An agent run's pipeline, and the caller may not cancel the run", body = serde_json::Value),
        (status = 409, description = "Pipeline is not active", body = serde_json::Value),
    ),
)]
pub async fn cancel_pipeline(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
) -> impl IntoResponse {
    let pipeline = match pipeline_in_repo(&state, &repo, id).await {
        Ok(pipeline) => pipeline,
        Err(error) => return error.into_response(),
    };
    // An agent run's pipeline is cancelled as the run: by the same people the
    // run's own cancel admits, and through the same transition, so its token
    // goes and the bot says so (card_231f9eb28ee3).
    if pipeline.trigger_type == rg_core::ci::AGENT_RUN_EVENT {
        match rg_core::agent::run::run_of_pipeline(&state.db, pipeline.id).await {
            Ok(Some(run)) if run.active == Some(true) => {
                return crate::api::agent_runs::cancel_response(
                    &state,
                    &repo,
                    run.id,
                    actor_id,
                    || Json(serde_json::json!({"id": id, "status": "canceled"})).into_response(),
                )
                .await;
            }
            Ok(Some(run)) => {
                let repo_admin =
                    match crate::api::repo_access::administers(&state, &repo, actor_id).await {
                        Ok(admin) => admin,
                        Err(error) => return error.into_response(),
                    };
                match rg_core::agent::run::may_cancel(&state.db, &run, actor_id, repo_admin).await {
                    Ok(true) => {}
                    Ok(false) => return crate::api::agent_runs::not_allowed().into_response(),
                    Err(error) => return AppError::from(error).into_response(),
                }
            }
            Ok(None) => {}
            Err(error) => return AppError::from(error).into_response(),
        }
    }

    match rg_db::ops::pipeline_ops::cancel_pipeline_chain(&state.db, id).await {
        Ok(true) => {
            crate::live_job_log::forget_ended(&state).await;
            state
                .post_push_context()
                .spawn_merges_after_cancel(&state.db, &pipeline);
            Json(serde_json::json!({"id": id, "status": "canceled"})).into_response()
        }
        // The pipeline finished on its own before the cancel landed. The
        // request was fine; the state moved.
        Ok(false) => AppError::conflict("pipeline is not active").into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

// ── Helpers ──────────────────────────────────────────────────────

/// Re-tie a pipeline id to the repository the gate admitted.
///
/// `{id}` / `{pipeline_id}` is an instance-wide `pipelines` primary key while
/// `RepoRead` / `RepoWrite` only ever prove something about `{owner}/{name}`, so
/// without this any pipeline on the instance could be read, retried or canceled
/// through the URL of a repository the caller happens to have access to. A
/// mismatch answers 404 rather than 403: a 403 would still confirm the id
/// exists, which is most of what an id-walking caller wants to learn.
///
/// Five handlers in this file spelled the comparison inline, in three different
/// shapes — `if pipeline.repo_id != repo.id`, a guarded `match` arm, and the
/// same arm again — and a comparison is the one form `global_id_anchor_guard`
/// cannot read: it sees a *call*, so an inline `if` is indistinguishable from no
/// anchor at all. Naming it is what puts `api/ci.rs` in that guard's `ANCHORED`
/// table, so the sixth pipeline route to be written is held to the anchor by the
/// build rather than by review.
///
/// It is `pub(crate)` because `api/artifacts.rs` and `api/ci_environments.rs`
/// need the identical rule and used to carry their own copies — the generator
/// this whole family of defects comes from is "the gate was copied into the next
/// module and drifted from the original". The copies had already drifted: the
/// artifacts one converted a database failure through `AppError::internal`,
/// which is an unconditional 500 and skips the `From<anyhow::Error>`
/// classification that turns a connection outage into a retryable 503.
pub(crate) async fn pipeline_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    pipeline_id: i64,
) -> Result<rg_db::entities::pipeline::Model, AppError> {
    match rg_db::ops::pipeline_ops::get_pipeline(&state.db, pipeline_id).await {
        Ok(Some(pipeline)) if pipeline.repo_id == repo.id => Ok(pipeline),
        Ok(_) => Err(AppError::not_found("pipeline not found")),
        Err(error) => Err(AppError::from(error)),
    }
}

pub(crate) async fn resolve_repo_storage_owner(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    route_owner: &str,
) -> Result<String, AppError> {
    if repo.org_id.is_some() {
        return Ok(route_owner.to_string());
    }

    rg_db::ops::user_ops::find_by_id(&state.db, repo.owner_id)
        .await
        .map_err(AppError::from)?
        .map(|user| user.username)
        .ok_or_else(|| AppError::internal("repository owner not found"))
}

/// The first line of each commit's message, keyed by the SHA asked for.
///
/// A pipeline outlives its commit: a force-push followed by garbage collection
/// leaves the row pointing at an object the repository no longer holds, and
/// the list has to keep answering for it. Such a SHA is simply absent from the
/// map. The message is what a run is *shown* under, never what it is acted on,
/// so a repository that cannot be opened or a commit that cannot be decoded is
/// logged and leaves the run without a subject rather than taking down the page
/// that is the only way to cancel or retry it. A database failure resolving
/// the storage owner is still the caller's error.
async fn commit_subjects(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    route_owner: &str,
    name: &str,
    mut shas: Vec<String>,
) -> Result<std::collections::HashMap<String, String>, AppError> {
    shas.sort_unstable();
    shas.dedup();
    if shas.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let owner = resolve_repo_storage_owner(state, repo, route_owner).await?;
    let repo_path = state.repo_root.join(format!("{owner}/{name}.git"));
    let read = rg_core::blocking::run_blocking_git("read pipeline commit subjects", {
        let repo_path = repo_path.clone();
        move || Ok(read_commit_subjects(&repo_path, &shas))
    })
    .await;
    match read {
        Ok(subjects) => Ok(subjects),
        Err(error) => {
            tracing::warn!(
                repo = %repo_path.display(),
                "pipeline commit subjects were not read: {error:#}"
            );
            Ok(std::collections::HashMap::new())
        }
    }
}

fn read_commit_subjects(
    repo_path: &std::path::Path,
    shas: &[String],
) -> std::collections::HashMap<String, String> {
    let mut subjects = std::collections::HashMap::with_capacity(shas.len());
    let repo = match rg_git::repository::open(repo_path) {
        Ok(repo) => repo,
        Err(error) => {
            tracing::warn!(
                repo = %repo_path.display(),
                "cannot open repository to read pipeline commit subjects: {error:#}"
            );
            return subjects;
        }
    };
    for sha in shas {
        match commit_subject(&repo, sha) {
            Ok(Some(subject)) => {
                subjects.insert(sha.clone(), subject);
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                repo = %repo_path.display(),
                commit = %sha,
                "cannot read a pipeline's commit subject: {error:#}"
            ),
        }
    }
    subjects
}

/// `None` when the repository does not hold `sha` (any more), or the commit's
/// message is empty.
fn commit_subject(repo: &gix::Repository, sha: &str) -> anyhow::Result<Option<String>> {
    let id = gix::ObjectId::from_hex(sha.as_bytes())
        .with_context(|| format!("pipeline commit SHA '{sha}' is not an object id"))?;
    let Some(object) = repo
        .try_find_object(id)
        .context("looking up the pipeline commit")?
    else {
        return Ok(None);
    };
    let commit = object
        .try_into_commit()
        .context("the pipeline commit SHA names an object that is not a commit")?;
    let message = commit
        .message_raw()
        .context("decoding the pipeline commit message")?;
    let message = String::from_utf8_lossy(message);
    let subject = message.lines().next().unwrap_or("").trim_end();
    Ok((!subject.is_empty()).then(|| subject.to_string()))
}

/// Keep "this stage belongs elsewhere" separate from "the ownership lookup
/// could not run". Callers may turn only the first outcome into a masked 404;
/// database failures keep their `AppError` classification (503 for an outage).
async fn job_belongs_to_pipeline(
    db: &rg_db::DatabaseConnection,
    pipeline_id: i64,
    stage_id: i64,
) -> Result<bool, AppError> {
    rg_db::ops::pipeline_ops::list_stages_by_pipeline(db, pipeline_id)
        .await
        .map(|stages| stages.iter().any(|stage| stage.id == stage_id))
        .map_err(AppError::from)
}

fn missing_pipeline_ref(ref_name: &str) -> AppError {
    AppError::conflict(format!("pipeline ref no longer exists: {ref_name}"))
}

/// The `409` for a pipeline whose ref is gone, or `None` while it is alive.
///
/// A `pull_request` pipeline is recorded against `refs/pull/<n>/head`, a name
/// Plombir Git writes into the pipeline row and never into the repository
/// (`rg_core::pull_request::ci::pull_request_ref`). Looked up as a git ref it
/// is always absent, so every retry of a pull request's run answered `409
/// pipeline ref no longer exists` and the button was dead (card_1d3af3ad4f55).
/// What keeps such a run alive is the pull request being open; once it is
/// merged or closed its runs are cancelled (`cancel_pull_request_ci`), and a
/// retry must not start them again.
///
/// A ref of the server's own is gone as well, except for the merge group that
/// is built from one: a run by hand could be started there once
/// (card_11b94dc347ac).
async fn gone_pipeline_ref(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    repo_path: &std::path::Path,
    trigger_type: &str,
    ref_name: &str,
) -> anyhow::Result<Option<AppError>> {
    if trigger_type == rg_core::pull_request::PULL_REQUEST_EVENT {
        if let Some(number) = rg_core::pull_request::pull_request_number_of_ref(ref_name) {
            let open = rg_db::ops::pull_request_ops::find_by_repo_and_number(db, repo_id, number)
                .await?
                .is_some_and(|pr| pr.state == "open");
            return Ok((!open).then(|| {
                AppError::conflict(format!(
                    "pull request #{number} is no longer open, so its pipeline cannot run again"
                ))
            }));
        }
    }
    if rg_git::ref_advertisement::is_server_owned(ref_name)
        && !rg_core::pull_request::external_head::is_merge_group(trigger_type, ref_name)
    {
        return Ok(Some(missing_pipeline_ref(ref_name)));
    }
    Ok(resolve_commit_sha(repo_path, ref_name)
        .await?
        .is_none()
        .then(|| missing_pipeline_ref(ref_name)))
}

/// The `workflow_dispatch` inputs a retry has to replay, read off the pipeline
/// row that recorded them.
///
/// `None` means the run carried none — every automatic producer, and every
/// manual run started with an empty map. A row written before the column
/// existed reads the same way: the values were never recorded anywhere, so the
/// retry re-resolves the workflow's own declarations rather than inventing
/// values, and a `required:` input the original caller supplied is refused by
/// name instead of being silently replaced.
///
/// Unreadable JSON is *ours* — this crate wrote it — and it is a 500 rather
/// than a retry that quietly runs with different inputs than the run it claims
/// to repeat.
fn stored_dispatch_inputs(
    pipeline: &rg_db::entities::pipeline::Model,
) -> Result<Option<std::collections::HashMap<String, String>>, AppError> {
    pipeline
        .dispatch_inputs
        .as_deref()
        .map(|stored| {
            serde_json::from_str(stored).map_err(|error| {
                AppError::internal(format!(
                    "pipeline {} recorded workflow_dispatch inputs that cannot be read back: \
                     {error}",
                    pipeline.id
                ))
            })
        })
        .transpose()
}

/// Recover the original `event_action` of `pipeline_id` from its persisted
/// jobs without requiring a schema migration.
///
/// Prefers `job_context.event_action` (the exact comma-separated trigger action
/// string, e.g. `"published,created,released"` or `"opened"`), checks
/// unexpanded `deferred_matrix` placeholders, and falls back to
/// `job_context.event.action` for pipelines created before `event_action` was
/// recorded separately.
async fn stored_event_action(
    db: &rg_db::DatabaseConnection,
    pipeline_id: i64,
) -> anyhow::Result<Option<String>> {
    let jobs =
        rg_db::ops::pipeline_ops::list_jobs_by_pipeline_without_logs(db, pipeline_id).await?;
    let mut fallback: Option<String> = None;
    for job in &jobs {
        if let Some(raw) = job.job_context.as_deref() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                if let Some(action) = value
                    .get("event_action")
                    .and_then(serde_json::Value::as_str)
                    .filter(|action| !action.is_empty())
                {
                    return Ok(Some(action.to_owned()));
                }
                if fallback.is_none() {
                    fallback = value
                        .get("event")
                        .and_then(|event| event.get("action"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|action| !action.is_empty())
                        .map(str::to_owned);
                }
            }
        }
        if let Some(raw) = job.deferred_matrix.as_deref() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                if let Some(action) = value
                    .get("job_context")
                    .and_then(|ctx| ctx.get("event_action"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|action| !action.is_empty())
                {
                    return Ok(Some(action.to_owned()));
                }
                if fallback.is_none() {
                    fallback = value
                        .get("job_context")
                        .and_then(|ctx| ctx.get("event"))
                        .and_then(|event| event.get("action"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|action| !action.is_empty())
                        .map(str::to_owned);
                }
            }
        }
    }
    Ok(fallback)
}

/// Close the producer side of deleted-ref cancellation for HTTP-created runs.
///
/// The deletion hook cancels every graph visible during its query. Manual and
/// retry requests can already have resolved a ref but still be awaiting config
/// discovery and graph insertion at that point. Once this exact graph exists,
/// re-read the ref; if deletion won, cancel only the graph this request made so
/// a later ref recreation or independent live run cannot be collateral damage.
async fn reconcile_published_pipeline_ref(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    repo_path: &std::path::Path,
    trigger_type: &str,
    ref_name: &str,
    pipeline_id: i64,
) -> Result<(), AppError> {
    match gone_pipeline_ref(db, repo_id, repo_path, trigger_type, ref_name).await {
        Ok(None) => Ok(()),
        Ok(Some(gone)) => {
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline_id)
                .await
                .map_err(AppError::from)?;
            Err(gone)
        }
        // An unreadable repository is not proof that its ref disappeared. The
        // resolver keeps the storage failure diagnostic and we avoid a false,
        // destructive cancellation, matching the post-push producer contract.
        Err(error) => Err(AppError::from(error)),
    }
}

/// The status a pipeline that has just been published has by now: a runner may be at it
/// already, and one with nothing to run is over. One that was deleted since was made all
/// the same: it is answered as it was made, so that nobody starts another in its place.
async fn status_of_published(
    db: &rg_db::DatabaseConnection,
    pipeline_id: i64,
) -> Result<String, AppError> {
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id).await?;
    Ok(pipeline.map_or_else(|| "pending".to_string(), |pipeline| pipeline.status))
}

/// The commit of the ref a client names to have it built or to see its form. A
/// name that is neither a branch nor a tag is answered like an absent one, so
/// the answer does not say whether the server keeps something there.
async fn resolve_named_ref(
    repo_path: &std::path::Path,
    ref_name: &str,
) -> anyhow::Result<Option<String>> {
    if rg_git::refname::is_branch_or_tag(ref_name) {
        return resolve_commit_sha(repo_path, ref_name).await;
    }
    rg_git::refname::validate_refname(ref_name)
        .map_err(|_| rg_core::error::invalid_request("invalid ref name"))?;
    Ok(None)
}

pub(crate) async fn resolve_commit_sha(
    repo_path: &std::path::Path,
    ref_name: &str,
) -> anyhow::Result<Option<String>> {
    resolve_commit_sha_with(repo_path, ref_name, resolve_commit_sha_sync).await
}

async fn resolve_commit_sha_with<F>(
    repo_path: &std::path::Path,
    ref_name: &str,
    lookup: F,
) -> anyhow::Result<Option<String>>
where
    F: FnOnce(&std::path::Path, &str) -> anyhow::Result<Option<String>> + Send + 'static,
{
    let repo_path = repo_path.to_path_buf();
    let ref_name = ref_name.to_owned();
    rg_core::blocking::run_blocking_git("resolve CI commit ref", move || {
        lookup(&repo_path, &ref_name)
    })
    .await
}

fn resolve_commit_sha_sync(
    repo_path: &std::path::Path,
    ref_name: &str,
) -> anyhow::Result<Option<String>> {
    // Same class as the CI gate in `rg_core::ci::has_ci_config`: `.ok()?` turned
    // "the server cannot open this repository" into "your ref is wrong" (the
    // caller answers 400 `cannot resolve commit SHA for ref`), with nothing in
    // the log to tell the two apart.
    let repo = match rg_git::repository::open(repo_path) {
        Ok(repo) => repo,
        Err(error) => {
            tracing::warn!(
                repo = %repo_path.display(),
                "cannot open repository while resolving a commit SHA: {:#}",
                error
            );
            return Err(crate::error::repository_storage_open_error(
                repo_path, error,
            ));
        }
    };

    // A reference lookup has the required three-valued contract: `None` is a
    // genuinely absent client ref, while I/O, malformed ref data and a missing
    // target object stay `Err` and become a retryable server failure.
    let ref_name_normalized = if ref_name.starts_with("refs/") {
        ref_name.to_string()
    } else {
        format!("refs/heads/{}", ref_name)
    };

    // A ref Git's grammar rejects — `main^`, `@{-1}`, `refs/heads/-x`, `a..b` —
    // is a deterministically wrong request, and every caller here takes the ref
    // straight from a client: the dispatch-schema query, the manual trigger
    // body, and the ref a retry/reconcile replays. gix refuses the same
    // spellings, but only as an anonymous validation error that `AppError::from`
    // reports as a 500, telling the caller to retry what can never work.
    rg_git::refname::validate_refname(&ref_name_normalized)
        .map_err(|_| rg_core::error::invalid_request("invalid ref name"))?;

    let mut reference = match repo
        .try_find_reference(ref_name_normalized.as_str())
        .with_context(|| format!("failed to look up ref {ref_name_normalized}"))?
    {
        Some(reference) => reference,
        None => return Ok(None),
    };
    let id = reference
        .peel_to_id()
        .with_context(|| format!("failed to peel ref {ref_name_normalized}"))?;
    id.object()
        .with_context(|| format!("failed to read object for ref {ref_name_normalized}"))?;
    Ok(Some(id.to_string()))
}

/// Canonical ref spelling shared by the form probe and the trigger itself.
///
/// If these endpoints resolve a bare/default ref differently, the form can be
/// valid for one commit while the POST immediately executes another.
fn canonical_pipeline_ref(requested: Option<&str>, default_branch: &str) -> String {
    let requested = requested.map(str::trim).unwrap_or_default();
    let requested = if requested.is_empty() {
        default_branch
    } else {
        requested
    };
    if requested.starts_with("refs/") {
        requested.to_owned()
    } else {
        format!("refs/heads/{requested}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// card_2a579d124e29: what a run reads of a pipeline it may not read. Every
    /// text field is filled with the fork author's text; after `hide_from_run`
    /// only the fields the server decides itself may still carry it. A field
    /// added to one of these responses breaks the literals below, and then
    /// this test, until it is either hidden or named here as the server's.
    #[test]
    fn a_hidden_pipeline_keeps_no_text_its_workflow_chose() {
        const SERVER_FIELDS: &[&str] = &[
            "commit_sha",
            "ref_name",
            "status",
            "trigger_type",
            "conclusion",
            "started_at",
            "finished_at",
            "created_at",
            "html_url",
        ];
        let text = || "fork text".to_string();
        let step = JobStepResponse {
            number: 1,
            name: text(),
            status: text(),
            conclusion: Some(text()),
            exit_code: Some(1),
            has_log: true,
            started_at: Some(text()),
            finished_at: Some(text()),
        };
        let mut job = JobSummaryResponse {
            id: 3,
            stage_id: 2,
            name: text(),
            display_name: Some(text()),
            image: Some(text()),
            script: text(),
            when_condition: text(),
            if_condition: Some(text()),
            allow_failure: false,
            timeout_seconds: None,
            environment_id: Some(4),
            environment_name: Some(text()),
            environment_url: Some(text()),
            status: text(),
            exit_code: Some(1),
            has_log: true,
            log_removed_at: None,
            started_at: Some(text()),
            finished_at: Some(text()),
            steps: vec![step],
            gate: None,
            waits_for: Some(2),
        };
        let mut stage = StageResponse {
            id: 2,
            pipeline_id: 1,
            name: text(),
            stage_order: 0,
            status: text(),
            started_at: Some(text()),
            finished_at: Some(text()),
        };
        let mut pipeline = PipelineResponse {
            id: 1,
            repo_id: 1,
            commit_sha: text(),
            ref_name: text(),
            status: text(),
            trigger_type: text(),
            triggered_by: Some(5),
            run_name: Some(text()),
            commit_message: Some(text()),
            waits_for: Some(2),
            started_at: Some(text()),
            finished_at: Some(text()),
            created_at: text(),
            html_url: Some(text()),
        };
        job.hide_from_run();
        stage.hide_from_run();
        pipeline.hide_from_run();
        let detail = serde_json::to_value(PipelineDetailResponse {
            pipeline,
            stages: vec![StageWithJobsResponse {
                stage,
                jobs: vec![job],
            }],
        })
        .unwrap();

        fn walk(value: &serde_json::Value, key: &str, leaks: &mut Vec<String>) {
            match value {
                serde_json::Value::String(text) => {
                    if !SERVER_FIELDS.contains(&key)
                        && text != rg_core::agent::trust::HIDDEN_FROM_RUN
                    {
                        leaks.push(format!("{key} = {text:?}"));
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| walk(item, key, leaks));
                }
                serde_json::Value::Object(fields) => {
                    for (field, value) in fields {
                        walk(value, field, leaks);
                    }
                }
                _ => {}
            }
        }
        let mut leaks = Vec::new();
        walk(&detail, "", &mut leaks);
        assert!(
            leaks.is_empty(),
            "a hidden pipeline still carries: {leaks:?}"
        );
    }

    fn commit_repo() -> (tempfile::TempDir, String, String) {
        let temp = tempfile::tempdir().expect("create repository tempdir");
        let git = rg_git::cli_gateway::GitCommandGateway::new().expect("git must be installed");
        git.run_or_bail(&["init", "-q", temp.path().to_str().unwrap()], None)
            .expect("init repository");
        for args in [
            vec!["config", "user.email", "ci@example.com"],
            vec!["config", "user.name", "CI"],
            vec!["commit", "--allow-empty", "-qm", "fixture"],
        ] {
            git.run_or_bail(&args, Some(temp.path()))
                .expect("create fixture commit");
        }
        let sha = git
            .run(&["rev-parse", "HEAD"], Some(temp.path()))
            .expect("resolve HEAD")
            .stdout_str()
            .trim()
            .to_string();
        let branch = git
            .run(&["symbolic-ref", "--short", "HEAD"], Some(temp.path()))
            .expect("resolve branch")
            .stdout_str()
            .trim()
            .to_string();
        (temp, sha, branch)
    }

    #[test]
    fn an_absent_ref_stays_a_client_negative_answer() {
        let (temp, _, _) = commit_repo();
        assert_eq!(
            resolve_commit_sha_sync(temp.path(), "refs/heads/missing").unwrap(),
            None
        );
    }

    /// card_11b94dc347ac: a merge group lives on a ref of the server's and is
    /// built again from there. Nothing else is, whatever its row says.
    #[tokio::test]
    async fn only_a_merge_group_runs_again_from_a_ref_of_the_servers() {
        let (temp, sha, _) = commit_repo();
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect test database");
        let group = "refs/merge-queue/1";
        let kept = "refs/plombir/pr/1/head";
        let pushed = "refs/custom/build";
        for ref_name in [group, kept, pushed] {
            rg_git::cli_gateway::GitCommandGateway::new()
                .expect("git must be installed")
                .run_or_bail(&["update-ref", ref_name, &sha], Some(temp.path()))
                .expect("write the ref");
        }
        for (event, ref_name, runs) in [
            ("merge_group", group, true),
            ("merge_group", kept, false),
            ("workflow_dispatch", group, false),
            ("workflow_dispatch", kept, false),
            // A person pushed that one, and the push started its pipeline.
            ("push", pushed, true),
        ] {
            let gone = gone_pipeline_ref(&db, 1, temp.path(), event, ref_name)
                .await
                .expect("look the ref up");
            assert_eq!(gone.is_none(), runs, "{event} of {ref_name}");
        }
    }

    #[test]
    fn a_ref_with_a_missing_commit_object_is_an_error() {
        let (temp, sha, branch) = commit_repo();
        let object_path = temp
            .path()
            .join(".git/objects")
            .join(&sha[..2])
            .join(&sha[2..]);
        assert!(
            object_path.exists(),
            "fixture must keep HEAD as a loose object"
        );
        std::fs::remove_file(object_path).expect("remove commit object");

        let error = resolve_commit_sha_sync(temp.path(), &branch)
            .expect_err("a dangling ref must not become an absent client ref");
        assert!(
            format!("{error:#}").contains("failed to peel ref"),
            "error must retain the object-store failure: {error:#}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_ci_ref_lookup_does_not_block_the_async_worker() {
        let (temp, _, branch) = commit_repo();
        let path = temp.path().to_path_buf();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            release_tx.send(()).expect("release delayed Git lookup");
        });
        let started = std::time::Instant::now();
        let lookup = tokio::spawn(async move {
            resolve_commit_sha_with(&path, &branch, move |path, branch| {
                entered_tx.send(()).expect("signal lookup start");
                release_rx.recv().expect("wait for lookup release");
                resolve_commit_sha_sync(path, branch)
            })
            .await
        });
        entered_rx.await.expect("blocking lookup must start");
        tokio::spawn(async {})
            .await
            .expect("cheap async task must run");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "the Git lookup held the only async worker"
        );
        assert!(lookup.await.expect("lookup task").unwrap().is_some());
        release.join().expect("release thread");
    }

    #[tokio::test]
    async fn job_pipeline_ownership_connection_outage_is_retryable() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect test database");
        db.clone().close().await.expect("close test database");

        let error = job_belongs_to_pipeline(&db, 1, 1)
            .await
            .expect_err("a closed pool cannot answer the ownership check");

        assert_eq!(
            error.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a connection outage must stay retryable instead of becoming false"
        );
    }
}
