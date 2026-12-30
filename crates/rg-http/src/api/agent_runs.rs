//! Agent runs as people see them (ADR-0001 D10; card_231f9eb28ee3,
//! card_f07e83bd6bf4).
//!
//! - `GET …/issues/{number}/agent-runs` — the runs of one issue, for its page:
//!   what each is doing, where its live log is, which pull request it opened
//!   or why it failed, and whether the reader may cancel it.
//! - `POST …/agent-runs/{id}/cancel` — cancel a run. The same transition the
//!   CI cancel of the run's pipeline takes ([`cancel_response`]), so every
//!   door refuses the same people.
//! - `POST …/issues/{number}/agent-question` — a run asks on its issue
//!   (`rg_core::agent::question`); nobody but a run is let in.
//! - `GET /users/bots/{bot}/agent-runs` — the bot's owner's page of its runs,
//!   in every repository.
//!
//! Who may cancel is the core's answer (`rg_core::agent::run::may_cancel`):
//! the person who asked for the run, the bot's owner, or an admin of the
//! repository. `can_cancel` is that answer for the reader, so the page shows
//! the button to exactly the people the route lets through.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::auth::AuthUser;
use super::bots::{owned_bot, repository_full_names};
use super::repo_access::{RepoAuthRead, RepoRead};
use crate::error::AppError;
use crate::AppState;

use rg_db::entities::agent_run;
use sea_orm::EntityTrait;

/// The answer to a request that has taken access or a profile away: `body` with
/// `200`, or `204` for a null one.
///
/// If an agent run that rested on it could not be stopped along with it, that is
/// a `202` with `agent_runs_stopping` beside whatever else the body says
/// (card_d00332c52b79): the change is made, and not all of it has happened.
pub(crate) fn withdrawn_answer(
    runs: rg_core::left_access::RunsEnded,
    body: serde_json::Value,
) -> Response {
    use rg_core::left_access::RunsEnded;
    use serde_json::Value;
    match (runs, body) {
        (RunsEnded::Now, Value::Null) => StatusCode::NO_CONTENT.into_response(),
        (RunsEnded::Now, body) => Json(body).into_response(),
        (RunsEnded::WithinAMinute, body) => {
            let mut fields = match body {
                Value::Object(fields) => fields,
                _ => serde_json::Map::new(),
            };
            fields.insert("agent_runs_stopping".to_string(), Value::Bool(true));
            (StatusCode::ACCEPTED, Json(fields)).into_response()
        }
    }
}

/// The question a run ended with.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentRunQuestion {
    /// The comment on the run's issue that asks it; `null` once that is deleted.
    pub comment_id: Option<i64>,
    /// The page of that comment, on a server that knows its external URL.
    pub url: Option<String>,
    /// Whether a comment on the issue that mentions the bot is still taken as an answer.
    /// The limits of its profile may refuse to start a run for it all the same.
    pub waiting: bool,
}

/// An issue created by an agent run.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentRunCreatedIssue {
    pub number: i64,
    /// The page of that issue, on a server that knows its external URL.
    pub url: Option<String>,
}

/// One agent run, as an issue page or the bot's owner reads it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentRunResponse {
    pub id: i64,
    /// The bot's username.
    pub bot: Option<String>,
    /// `owner/name` of the run's repository.
    pub repository: Option<String>,
    /// `queued`, `running`, `succeeded`, `asked`, `failed`, `timed_out` or
    /// `cancelled`. A run that `asked` has ended with a `question`; the answer starts
    /// another run.
    pub status: String,
    /// Whether the run is still under way.
    pub active: bool,
    /// 1 for the run of an issue, then one more per review iteration, and one more for
    /// each run an answer started.
    pub iteration: i64,
    /// The issue the run works on, if it still exists.
    pub issue_number: Option<i64>,
    /// The pull request the run opened, or the one an iteration works on.
    pub pull_request_number: Option<i64>,
    /// The pipeline of the run's latest attempt, whose page streams its log.
    pub pipeline_id: Option<i64>,
    pub failure_reason: Option<String>,
    /// What the run asked, if that is how it ended.
    pub question: Option<AgentRunQuestion>,
    /// Issues this run created, oldest first. Empty when it created none or when
    /// the viewer cannot read the repository.
    pub created_issues: Vec<AgentRunCreatedIssue>,
    /// Who asked for the run.
    pub triggered_by: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Seconds from the run's start to its end, or to now while it runs.
    pub duration_secs: i64,
    /// Whether the reader may cancel it now.
    pub can_cancel: bool,
}

/// The rows of `runs` as the reader `viewer` sees them; `repo_admin` says
/// whether the reader administers the repository (for a list spanning
/// several, the caller asks per run through `admin_of`).
async fn describe(
    state: &AppState,
    runs: Vec<agent_run::Model>,
    viewer: Option<i64>,
    mut admin_of: impl FnMut(i64) -> Option<bool>,
) -> Result<Vec<AgentRunResponse>, AppError> {
    let db = &state.db;
    let repository_ids: Vec<i64> = runs.iter().map(|run| run.repository_id).collect();
    let repositories = repository_full_names(state, viewer, &repository_ids)
        .await
        .map_err(AppError::from)?;
    let mut account_ids: Vec<i64> = runs
        .iter()
        .flat_map(|run| [run.bot_id, run.triggered_by])
        .collect();
    account_ids.sort_unstable();
    account_ids.dedup();
    let accounts: HashMap<i64, rg_db::entities::user::Model> =
        rg_db::ops::user_ops::find_by_ids(db, &account_ids)
            .await
            .map_err(AppError::from)?
            .into_iter()
            .map(|user| (user.id, user))
            .collect();
    let name_of = |id: i64| accounts.get(&id).map(|user| user.username.clone());
    let run_ids: Vec<i64> = runs.iter().map(|run| run.id).collect();
    let created_rows = rg_db::ops::agent_run_created_issue_ops::by_runs(db, &run_ids)
        .await
        .map_err(AppError::from)?;
    let mut created_by_run: HashMap<i64, Vec<i64>> = HashMap::new();
    for row in &created_rows {
        if let Some(issue_id) = row.issue_id {
            created_by_run.entry(row.run_id).or_default().push(issue_id);
        }
    }
    let mut issue_ids: Vec<i64> = runs
        .iter()
        .filter_map(|run| run.issue_id)
        .chain(created_rows.iter().filter_map(|row| row.issue_id))
        .collect();
    issue_ids.sort_unstable();
    issue_ids.dedup();
    let issues: HashMap<i64, rg_db::entities::issue::Model> =
        rg_db::ops::issue_ops::find_by_ids(db, &issue_ids)
            .await
            .map_err(AppError::from)?
            .into_iter()
            .map(|issue| (issue.id, issue))
            .collect();
    let pull_request_of =
        |run: &agent_run::Model| run.pull_request_id.or(run.result_pull_request_id);
    let pull_request_ids: Vec<i64> = runs.iter().filter_map(pull_request_of).collect();
    let pull_requests: HashMap<i64, i64> =
        rg_db::ops::pull_request_ops::numbers_by_ids(db, &pull_request_ids)
            .await
            .map_err(AppError::from)?
            .into_iter()
            .map(|((_, id), number)| (id, number))
            .collect();
    let pipelines = rg_db::ops::agent_run_ops::last_pipelines_of_runs(db, &run_ids)
        .await
        .map_err(AppError::from)?;
    let questions = rg_core::agent::question::asked_by(db, &runs, &issues)
        .await
        .map_err(AppError::from)?;
    let canceller = match viewer {
        Some(viewer) if runs.iter().any(|run| run.active == Some(true)) => {
            let cancels = rg_core::agent::run::cancels_runs(db, viewer)
                .await
                .map_err(AppError::from)?;
            cancels.then_some(viewer)
        }
        _ => None,
    };
    let now = chrono::Utc::now();
    let mut described = Vec::with_capacity(runs.len());
    for run in runs {
        let issue_number = run
            .issue_id
            .and_then(|id| issues.get(&id))
            .map(|issue| issue.number);
        let pull_request_number =
            pull_request_of(&run).and_then(|id| pull_requests.get(&id).copied());
        let pipeline_id = pipelines.get(&run.id).copied();
        let active = run.active == Some(true);
        let can_cancel = match (canceller, active, admin_of(run.repository_id)) {
            (Some(viewer), true, Some(repo_admin)) => {
                let bot = accounts.get(&run.bot_id);
                rg_core::agent::run::is_theirs_to_cancel(&run, bot, viewer, repo_admin)
            }
            _ => false,
        };
        let repo_owner_name = repositories
            .get(&run.repository_id)
            .and_then(|full_name| full_name.split_once('/'));
        let question = questions
            .get(&run.id)
            .filter(|_| repositories.contains_key(&run.repository_id))
            .map(|asked| {
                let page = repo_owner_name.zip(issue_number.zip(asked.comment_id));
                AgentRunQuestion {
                    comment_id: asked.comment_id,
                    url: page.and_then(|((owner, name), (issue, comment))| {
                        crate::html_url::Links::new(state, owner, name)
                            .issue_comment(issue, comment)
                    }),
                    waiting: asked.is_waiting,
                }
            });
        let created_issues = if repositories.contains_key(&run.repository_id) {
            created_by_run
                .get(&run.id)
                .into_iter()
                .flatten()
                .filter_map(|id| issues.get(id))
                .map(|issue| AgentRunCreatedIssue {
                    number: issue.number,
                    url: repo_owner_name.and_then(|(owner, name)| {
                        crate::html_url::Links::new(state, owner, name).issue(issue.number)
                    }),
                })
                .collect()
        } else {
            Vec::new()
        };
        let duration_secs = (run.finished_at.unwrap_or(now) - run.created_at)
            .num_seconds()
            .max(0);
        described.push(AgentRunResponse {
            id: run.id,
            bot: name_of(run.bot_id),
            repository: repositories.get(&run.repository_id).cloned(),
            status: run.status,
            active,
            iteration: run.iteration,
            issue_number,
            pull_request_number,
            pipeline_id,
            failure_reason: run.failure_reason,
            question,
            created_issues,
            triggered_by: name_of(run.triggered_by),
            created_at: run.created_at,
            finished_at: run.finished_at,
            duration_secs,
            can_cancel,
        });
    }
    Ok(described)
}

/// GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues/{number}/agent-runs",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "The issue's number"),
    ),
    responses(
        (status = 200, description = "The issue's agent runs, newest first", body = Vec<AgentRunResponse>),
        (status = 404, description = "No such issue", body = serde_json::Value),
    ),
)]
pub async fn list_issue_agent_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
) -> Response {
    let issue = match rg_core::issue::get_issue(&state.db, repo.id, number).await {
        Ok(issue) => issue,
        Err(error) => return AppError::from(error).into_response(),
    };
    let runs = match rg_db::ops::agent_run_ops::runs_of_issue(&state.db, issue.id).await {
        Ok(runs) => runs,
        Err(error) => return AppError::from(error).into_response(),
    };
    let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);
    let repo_admin = match viewer {
        Some(viewer) if runs.iter().any(|run| run.active == Some(true)) => {
            match super::repo_access::administers(&state, &repo, viewer).await {
                Ok(admin) => admin,
                Err(error) => return error.into_response(),
            }
        }
        _ => false,
    };
    let repo_id = repo.id;
    match describe(&state, runs, viewer, |id| {
        (id == repo_id).then_some(repo_admin)
    })
    .await
    {
        Ok(runs) => (StatusCode::OK, Json(runs)).into_response(),
        Err(error) => error.into_response(),
    }
}

/// What an agent run asks.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AskQuestionRequest {
    /// The question, in Markdown: at most 8192 characters.
    #[serde(default)]
    pub body: String,
}

/// POST /api/v1/repos/{owner}/{name}/issues/{number}/agent-question
///
/// Kept, not posted: the question appears on the issue once the run has ended.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues/{number}/agent-question",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "The number of the run's issue"),
    ),
    request_body(content = AskQuestionRequest),
    responses(
        (status = 202, description = "Kept, in place of an earlier one; posted once the run ends", body = serde_json::Value),
        (status = 400, description = "The question is empty or too long", body = serde_json::Value),
        (status = 403, description = "Not the issue of this run", body = serde_json::Value),
        (status = 404, description = "No such issue, or no agent run makes this request", body = serde_json::Value),
        (status = 409, description = "The run has ended, or has opened a pull request", body = serde_json::Value),
    ),
)]
pub async fn ask_question(
    State(state): State<AppState>,
    Path((_owner, _name, number)): Path<(String, String, i64)>,
    RepoAuthRead { repo, .. }: RepoAuthRead,
    Json(request): Json<AskQuestionRequest>,
) -> Response {
    match rg_core::agent::question::ask(
        &state.db_pools(),
        repo.id,
        number,
        &request.body,
        &state.encryption_key,
    )
    .await
    {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "kept",
                "message": "Your question is posted on the issue once this run has ended. End it \
                            now, without opening a pull request.",
            })),
        )
            .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// POST /api/v1/repos/{owner}/{name}/agent-runs/{id}/cancel
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/agent-runs/{id}/cancel",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "The agent run's id"),
    ),
    responses(
        (status = 200, description = "This request cancelled the run", body = serde_json::Value),
        (status = 403, description = "The caller may not cancel this run", body = serde_json::Value),
        (status = 404, description = "No such run in this repository", body = serde_json::Value),
        (status = 409, description = "The run has already ended", body = serde_json::Value),
    ),
)]
pub async fn cancel_agent_run(
    State(state): State<AppState>,
    Path((_owner, _name, id)): Path<(String, String, i64)>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
) -> Response {
    let run = match run_in_repo(&state, &repo, id).await {
        Ok(run) => run,
        Err(error) => return error.into_response(),
    };
    cancel_response(&state, &repo, run.id, actor_id, cancelled).await
}

/// The answer to the request that cancelled a run.
fn cancelled() -> Response {
    (
        StatusCode::OK,
        Json(serde_json::json!({ "cancelled": true })),
    )
        .into_response()
}

/// POST /api/v1/users/bots/{bot}/agent-runs/{id}/cancel
///
/// The bot owner's own door to a cancel. The repository's route asks for read
/// access first, and a run goes on spending its bot owner's model key in a
/// repository the owner can no longer read (card_e574bdc1b5c0).
#[utoipa::path(
    post,
    path = "/users/bots/{bot}/agent-runs/{id}/cancel",
    tag = "Users",
    params(
        ("bot" = String, Path, description = "The bot's username"),
        ("id" = i64, Path, description = "The agent run's id"),
    ),
    responses(
        (status = 200, description = "This request cancelled the run", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "No such bot of the caller's, or no such run of the bot", body = serde_json::Value),
        (status = 409, description = "The run has already ended", body = serde_json::Value),
    ),
)]
pub async fn cancel_bot_agent_run(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    Path((bot, id)): Path<(String, i64)>,
) -> Response {
    let bot = match owned_bot(&state, user_id, &bot).await {
        Ok(bot) => bot,
        Err(error) => return error.into_response(),
    };
    let run = match run_of_bot(&state, &bot, id).await {
        Ok(run) => run,
        Err(error) => return error.into_response(),
    };
    cancel_as(&state, run.id, user_id, false, cancelled).await
}

/// Agent run `id`, if it is a run of `bot`. A run of another bot is the same
/// `404` as no run.
async fn run_of_bot(
    state: &AppState,
    bot: &rg_db::entities::user::Model,
    id: i64,
) -> Result<agent_run::Model, AppError> {
    agent_run::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(|error| AppError::from(anyhow::Error::from(error)))?
        .filter(|run| run.bot_id == bot.id)
        .ok_or_else(|| AppError::not_found("agent run not found"))
}

/// Agent run `id`, if it is a run of `repo`. A run of another repository is
/// the same `404` as no run: its id says nothing about whether it exists.
async fn run_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    id: i64,
) -> Result<agent_run::Model, AppError> {
    agent_run::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(|error| AppError::from(anyhow::Error::from(error)))?
        .filter(|run| run.repository_id == repo.id)
        .ok_or_else(|| AppError::not_found("agent run not found"))
}

/// How many of a bot's runs its owner's page lists.
const BOT_RUNS_LISTED: u64 = 100;

/// GET /api/v1/users/bots/{bot}/agent-runs
#[utoipa::path(
    get,
    path = "/users/bots/{bot}/agent-runs",
    tag = "Users",
    params(("bot" = String, Path, description = "The bot's username")),
    responses(
        (status = 200, description = "The bot's latest agent runs, newest first", body = Vec<AgentRunResponse>),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "No such bot of the caller's", body = serde_json::Value),
    ),
)]
pub async fn list_bot_agent_runs(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    Path(bot): Path<String>,
) -> Response {
    let bot = match owned_bot(&state, user_id, &bot).await {
        Ok(bot) => bot,
        Err(error) => return error.into_response(),
    };
    let runs =
        match rg_db::ops::agent_run_ops::recent_runs_of_bot(&state.db, bot.id, BOT_RUNS_LISTED)
            .await
        {
            Ok(runs) => runs,
            Err(error) => return AppError::from(error).into_response(),
        };
    // The owner may cancel every run of their bot (`may_cancel`); whether they
    // also administer a repository does not change that.
    match describe(&state, runs, Some(user_id), |_| Some(false)).await {
        Ok(runs) => (StatusCode::OK, Json(runs)).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Cancel run `run_id` for `actor_id`, answering `ok` when this request
/// cancelled it; every door to a cancel (this module's route, the CI cancel
/// of the run's pipeline) refuses the same way.
pub(crate) async fn cancel_response(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    run_id: i64,
    actor_id: i64,
    ok: impl FnOnce() -> axum::response::Response,
) -> axum::response::Response {
    let repo_admin = match crate::api::repo_access::administers(state, repo, actor_id).await {
        Ok(admin) => admin,
        Err(error) => return error.into_response(),
    };
    cancel_as(state, run_id, actor_id, repo_admin, ok).await
}

async fn cancel_as(
    state: &AppState,
    run_id: i64,
    actor_id: i64,
    repo_admin: bool,
    ok: impl FnOnce() -> axum::response::Response,
) -> axum::response::Response {
    match rg_core::agent::run::cancel(&state.db_pools(), run_id, actor_id, repo_admin).await {
        Ok(rg_core::agent::run::CancelOutcome::Cancelled) => {
            crate::live_job_log::forget_ended(state).await;
            ok()
        }
        Ok(rg_core::agent::run::CancelOutcome::AlreadyEnded) => {
            AppError::conflict("the agent run has already ended").into_response()
        }
        Ok(rg_core::agent::run::CancelOutcome::NotAllowed) => not_allowed().into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// The refusal for a caller who may not cancel a run.
pub(crate) fn not_allowed() -> AppError {
    AppError::forbidden(
        "only the person who started this agent run, the bot's owner or a repository admin may cancel it",
    )
}
