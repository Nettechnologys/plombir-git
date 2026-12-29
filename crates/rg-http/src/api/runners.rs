//! REST API handlers for CI/CD Runners.

use axum::body::Body;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::api::access_audit::{grant_actor, record_instance_credential, InstanceResource};
use crate::api::admin::InstanceAdmin;
use crate::api::auth::SudoUser;
use crate::api::body_room;
use crate::api::repo_access::RepoAdmin;
use crate::error::AppError;
use crate::stored_file::{Asked, Packing, StoredFile};
use crate::AppState;
use utoipa::{IntoParams, ToSchema};

/// The declared ceiling for one job-log upload.
///
/// The runner posts a job's whole output in a single request, so this is the
/// ceiling on an entire build's log rather than on a chunk of one — and a
/// verbose build (`cargo build -v`, `npm ci`, `docker build`) clears Axum's
/// hidden 2 MiB `DefaultBodyLimit` without trying. Left unstated, that default
/// turned a long build's diagnosis into a job with no log at all.
///
/// The number is bounded by what the log then costs downstream rather than by
/// what a build can print: the body is masked in memory, broadcast whole to
/// every websocket subscriber of the job, and stored by rewriting the job row's
/// whole `log` column. `rg_runner::api` trims to the same ceiling before it
/// sends, so an over-long log arrives shortened and marked instead of being
/// refused.
pub(crate) const JOB_LOG_MAX_BYTES: usize = 8 * 1024 * 1024;

/// What one archive of a cache or of an artifact may have, that a runner sends:
/// `[ci].archive_max_mb`, which the server's own runner is held to as well.
///
/// The route's `Wrap::runner_auth_with_body_limit` layers it and the handlers
/// stop at it, so the two are one number. The archive never becomes a heap
/// buffer of this size — [`stage_cache_archive`] spools it — so it bounds what a
/// job may store, not what a request may cost this process.
pub(crate) fn archive_max_bytes(state: &AppState) -> usize {
    let most = state.storage_limits.ci_archive_max_bytes;
    most.map_or(usize::MAX, |most| {
        usize::try_from(most).unwrap_or(usize::MAX)
    })
}

// ── Request/Response types ─────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct RegisterRunnerRequest {
    /// Repository scope in human-addressable `owner/name` form.
    pub repository: String,
    pub name: String,
    pub labels: Option<Vec<String>>,
    pub version: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct RegisterRunnerResponse {
    id: i64,
    token: String,
    repository: String,
    message: String,
}

#[derive(Serialize, ToSchema)]
pub struct HeartbeatResponse {
    status: String,
    server_time: String,
}

/// What the server holds about a job its runner is executing.
#[derive(Serialize, ToSchema)]
pub struct RunnerJobStatusResponse {
    job_id: i64,
    /// The job row's status, verbatim.
    status: String,
    /// Whether the job is still work this runner should be doing. `false`
    /// means it was canceled or otherwise settled behind the runner's back,
    /// and the runner should stop executing it and publish nothing.
    active: bool,
}

#[derive(Serialize, ToSchema)]
pub struct PollJobResponse {
    job_id: i64,
    /// Which hand-out of the job this is, from 1. A runner sends it back with
    /// every report about the job ([`rg_core::ci::JOB_ATTEMPT_HEADER`]).
    attempt: i64,
    pipeline_id: i64,
    stage_id: i64,
    name: String,
    script: Vec<String>,
    image: Option<String>,
    /// The labels the job asks for (`runs-on:`, `tags:`). A runner with an image
    /// for one of them runs a job without an `image` in it.
    tags: Vec<String>,
    variables: Option<serde_json::Value>,
    cache_key: Option<String>,
    cache_paths: Option<Vec<String>>,
    /// Name the artifact this job publishes is stored under, and the
    /// workspace-relative paths packed into it. Both are `None` when the job
    /// declares no artifact — the runner uploads nothing in that case.
    artifact_name: Option<String>,
    artifact_paths: Option<Vec<String>>,
    timeout: i64,
    /// The job's steps, for a job translated from an Actions workflow: the
    /// runner executes them one by one and reports each through
    /// `POST .../steps/{number}`. `None` for a native job, whose `script` is
    /// the one program it runs. Only a runner that speaks
    /// [`rg_core::ci::STEPS_PROTOCOL`] is ever handed one.
    #[schema(value_type = Option<Vec<Object>>)]
    steps: Option<Vec<serde_json::Value>>,
    /// What each job this one needs left — `{result, outputs}` by the id its
    /// expressions use. Empty for a job that needs none, and for a native job.
    #[schema(value_type = Object)]
    needs: serde_json::Map<String, serde_json::Value>,
    /// The job's `outputs:` templates, resolved by the runner after the last
    /// step and sent back with `finish`.
    outputs: std::collections::BTreeMap<String, String>,
    /// The job's `services:` — `{key, image, env, ports, credentials,
    /// health}` — which the runner starts before the first step. Only a runner
    /// that speaks [`rg_core::ci::SERVICES_PROTOCOL`] is ever handed a job
    /// that has any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<Object>)]
    services: Vec<serde_json::Value>,
    /// For an Actions job: the names among `variables` that are the secrets
    /// it names — the only ones it was given — of which each step gets the
    /// ones its own `secrets` lists. Only a runner that speaks
    /// [`rg_core::ci::SCOPED_SECRETS_PROTOCOL`] is ever handed a job that names
    /// any. Absent for a job that does not scope its secrets.
    #[serde(skip_serializing_if = "Option::is_none")]
    secrets: Option<std::collections::BTreeSet<String>>,
    /// For an agent run's job: the hosts it may reach and the image of the
    /// egress proxy the runner starts beside it (ADR-0001 D8). Only a runner
    /// that speaks [`rg_core::ci::EGRESS_PROTOCOL`] is ever handed one; it
    /// runs the job on an internal network with that proxy as its only way
    /// out.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    egress: Option<rg_core::agent::egress::EgressPolicy>,
    /// The ref whose `RUNNER_TOOL_CACHE` the job uses, kept by the runner from
    /// one job of that ref to the next; `null` for a job that gets an empty one
    /// of its own. A runner that does not read this keeps one for all its jobs.
    tool_cache_ref: Option<String>,
    /// Whose job this is: a runner that shares its machine keeps the tool caches
    /// of repositories apart by it. Unlike the name, a new repository never has
    /// the one of another. A runner that does not read this goes by the name.
    repository_id: i64,
    /// The ref of the default branch, for a job with a `tool_cache_ref`: what that
    /// one begins with is a copy of the tools kept for this one. A runner that does
    /// not read this begins with nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_cache_default_ref: Option<String>,
    /// The caches and the artifact whose `if:` the runner answers between the
    /// steps — `{after, uses, condition, env, matrix, does}`. A runner below
    /// [`rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL`] does not read it, and runs
    /// the job as it did before there were any; the job's log says what that
    /// left undone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<Object>)]
    actions: Vec<serde_json::Value>,
    /// The bytes one archive of a cache or of an artifact may have
    /// (`[ci].archive_max_mb`), `null` for no limit. An artifact past it fails
    /// the job, and a cache past it is not saved. A runner that does not read
    /// this sends up to 1 GiB, and what is over the limit is answered `413`.
    archive_max_bytes: Option<u64>,
    /// The JSON event payload written to `$GITHUB_EVENT_PATH` (`event.json`).
    /// Absent for older jobs or native runs; older runners ignore unknown fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    event: Option<serde_json::Value>,
}

/// The job context as `pipeline_jobs.job_context` stores it.
#[derive(Deserialize, Default)]
struct StoredJobContext {
    #[serde(default)]
    needs: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    needed_calls: rg_core::ci::NeededCalls,
    #[serde(default)]
    outputs: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    env_outputs: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    services: Vec<serde_json::Value>,
    #[serde(default)]
    secrets: Option<std::collections::BTreeSet<String>>,
    #[serde(default)]
    token_scopes: Option<String>,
    #[serde(default)]
    actions: Vec<serde_json::Value>,
    #[serde(default)]
    settled_actions: Option<StoredSettledActions>,
    #[serde(default)]
    event: Option<serde_json::Value>,
}

/// The cache and the artifact of a job whose runner decides `actions` itself,
/// each a key or a name, and the paths.
#[derive(Deserialize, Default)]
#[serde(default)]
struct StoredSettledActions {
    cache: Option<(String, Vec<String>)>,
    artifact: Option<(String, Vec<String>)>,
}

impl StoredJobContext {
    /// Whether one of the actions the job's runner decides on is a cache.
    fn may_cache(&self) -> bool {
        self.actions.iter().any(|action| {
            let does = &action["does"];
            does.get("cache").is_some()
                || does.get("cache_restore").is_some()
                || does.get("cache_save").is_some()
        })
    }

    /// What the log of a job says that ran on a runner of `protocol`: where the
    /// run was not what the workflow says, because such a runner does not know
    /// how. `None` when it knows, or the job asks for none of it.
    ///
    /// Such a job is not kept from the runner. It ran there before the server
    /// was upgraded, and it runs there as it did: a refusal would stop workflows
    /// that work. What an older version refused to read at all is another
    /// matter, and so is what an old runner would give away: see [`lacking`].
    fn done_otherwise_by(
        &self,
        protocol: u32,
        steps: Option<&str>,
        has_legacy_artifact: bool,
    ) -> Option<String> {
        if protocol >= rg_core::ci::ARTIFACTS_PROTOCOL {
            return None;
        }
        let mut done = Vec::new();
        if protocol < rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL {
            let steps: Vec<serde_json::Value> = stored(steps);
            for action in &self.actions {
                let uses = action["uses"].as_str().unwrap_or_default();
                if action["answered_before"] != true {
                    done.push(format!(
                        "not run: {uses} (if: {}), for this runner cannot decide such an if:",
                        action["condition"].as_str().unwrap_or_default()
                    ));
                } else if action["does"].get("decided").is_none() {
                    // The runner went by the job's row, which knows nothing of the
                    // steps.
                    done.push(format!(
                        "{uses} read the variables of the workflow's own env:, whatever a step \
                         wrote to $GITHUB_ENV"
                    ));
                }
                if let Some(id) = action["id"].as_str() {
                    let read = format!("steps.{id}.");
                    let reads = |text: &serde_json::Value| text.to_string().contains(&read);
                    if steps.iter().any(reads)
                        || self.outputs.values().any(|output| output.contains(&read))
                    {
                        done.push(format!(
                            "{read}* was empty, for this runner does not tell of {uses}"
                        ));
                    }
                }
            }
            let is_the_url = |name: &str| name == rg_core::ci::ENVIRONMENT_URL;
            let env_outputs = self.env_outputs.keys().filter(|name| !is_the_url(name));
            let env_outputs = env_outputs.cloned().collect::<Vec<_>>();
            if !env_outputs.is_empty() {
                done.push(format!(
                    "outputs: {} read the variables of the workflow's own env:, whatever a step \
                     wrote to $GITHUB_ENV",
                    env_outputs.join(", ")
                ));
            }
            if self.outputs.keys().any(|name| !is_the_url(name)) || !env_outputs.is_empty() {
                done.push("if the job failed, its outputs: are empty".to_owned());
            }
            if let Some(url) = self.env_outputs.get(rg_core::ci::ENVIRONMENT_URL) {
                if url.contains("${{ env.") {
                    done.push(
                        "environment.url read the variables of the workflow's own env:, whatever a \
                         step wrote to $GITHUB_ENV"
                            .to_owned(),
                    );
                }
                done.push("if the job failed, it has no environment.url".to_owned());
            }
            // The first step has only what the workflow declares.
            let read = steps
                .iter()
                .skip(1)
                .filter(|step| reads_env(&step["reads_env"]));
            let read = read
                .map(|step| step["name"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            if !read.is_empty() {
                done.push(format!(
                    "${{{{ env.* }}}} in the steps {} was the workflow's own env:, whatever a step \
                     wrote to $GITHUB_ENV",
                    read.join(", ")
                ));
            }
            for step in &steps {
                let condition = step["condition"].as_str().unwrap_or_default();
                let differs = rg_core::ci::answered_otherwise_before(condition);
                if !differs.is_empty() {
                    done.push(format!(
                        "if: {condition} may have been answered otherwise. On this runner {}",
                        differs.join("; ")
                    ));
                }
            }
        }
        // Round 3 H3: an Actions job whose sole trailing `actions/upload-artifact`
        // omitted `include-hidden-files` may still run on a runner below protocol 11,
        // which packs hidden files (unlike protocol 11's GitHub-compatible default `false`).
        if steps.is_some()
            && (has_legacy_artifact
                || self
                    .actions
                    .iter()
                    .any(|action| action["does"].get("artifact").is_some()))
        {
            done.push(
                "actions/upload-artifact ran on a runner below protocol 11, which still includes \
                 hidden files (set include-hidden-files: false explicitly to require protocol 11)"
                    .to_owned(),
            );
        }
        if done.is_empty() {
            return None;
        }
        Some(format!(
            "[plombir-git] The runner of this job is older than this server, and did not all of \
             what the workflow says. Update plombir-git-runner.\n{}",
            done.iter()
                .map(|line| format!("[plombir-git] - {line}\n"))
                .collect::<String>()
        ))
    }
}

/// Whether the `reads_env` of a step ([`rg_core::ci`] stores it) names an `env.*`:
/// a script is there for any variable of the job it reads.
fn reads_env(reads: &serde_json::Value) -> bool {
    let mut script = reads["run"].as_array().into_iter().flatten();
    !reads["env"].is_null()
        || !reads["working_directory"].is_null()
        || script.any(|piece| piece.get("env").is_some())
}

/// Whether a job may restore and save a cache: it has one, or its runner may
/// take one between the steps.
// Legacy Actions clients send only a key. Match the definition carried by
// this job, keeping native CI in its own (unversioned, mutable) namespace.
fn cache_version_for_job(
    job: &rg_db::entities::pipeline_job::Model,
    key: &str,
    supplied: Option<&str>,
    saving: bool,
) -> Result<Option<String>, AppError> {
    let context: StoredJobContext = stored(job.job_context.as_deref());
    if job.steps.is_none() && !context.may_cache() && supplied.is_none() && job.cache_key.is_some()
    {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    let mut versioned = false;
    for action in &context.actions {
        let does = &action["does"];
        for kind in ["cache_save", "cache_restore", "cache"] {
            let Some(spec) = does.get(kind) else { continue };
            versioned |= kind != "cache";
            if saving
                && kind == "cache_restore"
                && (spec["save_on_success"] != true || spec["lookup_only"] == true)
            {
                continue;
            }
            if !saving && kind == "cache_save" {
                continue;
            }
            if kind != "cache" && supplied.is_none() {
                continue;
            }
            if let Some(paths) = spec
                .get("paths")
                .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            {
                candidates.push((spec["key"].as_str().unwrap_or_default().to_owned(), paths));
            }
        }
    }
    if !versioned {
        if let Some(pair) = context.settled_actions.and_then(|s| s.cache) {
            candidates.push(pair);
        }
        if let (Some(name), Some(paths)) = (&job.cache_key, &job.cache_paths) {
            candidates.push((name.clone(), stored(Some(paths))));
        }
    }
    for (name, paths) in candidates {
        if supplied.is_none() && key != name && !name.contains('$') {
            continue;
        }
        if paths.is_empty() {
            continue;
        }
        let version = rg_core::ci::cache_paths_version(&paths);
        if let Some(value) = supplied {
            if version != value && !paths.iter().any(|p| p.contains('$')) {
                continue;
            }
            return Ok(Some(value.to_owned()));
        }
        return Ok(Some(version));
    }
    Err(AppError::bad_request(
        "job has no matching cache declaration for this operation and path version",
    ))
}

fn has_a_cache(job: &rg_db::entities::pipeline_job::Model) -> bool {
    job.cache_key.is_some() || stored::<StoredJobContext>(job.job_context.as_deref()).may_cache()
}

/// The artifact declaration as `pipeline_jobs.artifacts` stores it.
#[derive(Deserialize)]
struct StoredJobArtifacts {
    name: String,
    paths: Vec<String>,
}

#[derive(Deserialize, IntoParams)]
pub struct PollJobQuery {
    pub timeout: Option<u64>, // seconds, default 30
}

#[derive(Serialize, ToSchema)]
pub struct RunnerInfoResponse {
    id: i64,
    repo_id: Option<i64>,
    repository: Option<String>,
    name: String,
    status: String,
    labels: String,
    last_seen_at: String,
    version: Option<String>,
    os: Option<String>,
    arch: Option<String>,
}

async fn runner_info_response(
    state: &AppState,
    runner: rg_db::entities::runner::Model,
) -> Result<RunnerInfoResponse, AppError> {
    let repository = match runner.repo_id {
        Some(repo_id) => {
            let (owner, name) = rg_core::repo::service::repository_identity(&state.db, repo_id)
                .await
                .map_err(AppError::from)?;
            Some(format!("{owner}/{name}"))
        }
        None => None,
    };
    Ok(RunnerInfoResponse {
        id: runner.id,
        repo_id: runner.repo_id,
        repository,
        name: runner.name,
        status: runner.status,
        labels: runner.labels,
        last_seen_at: runner.last_seen_at.to_string(),
        version: runner.version,
        os: runner.os,
        arch: runner.arch,
    })
}

/// GET /api/v1/admin/runners/:id
/// Get runner details (admin only).
#[utoipa::path(
    get,
    path = "/admin/runners/{id}",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = RunnerInfoResponse),
        (status = 404, description = "Not found", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_runner_admin(
    State(state): State<AppState>,
    _admin: InstanceAdmin,
    Path(runner_id): Path<i64>,
) -> impl IntoResponse {
    match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
        Ok(Some(runner)) => match runner_info_response(&state, runner).await {
            Ok(response) => (StatusCode::OK, Json(response)).into_response(),
            Err(error) => error.into_response(),
        },
        Ok(None) => AppError::not_found("runner not found").into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "get_runner_admin failed");
            AppError::from(e).into_response()
        }
    }
}

// ── Handlers ─────────────────────────────────────────────

/// POST /api/v1/runners/register
/// Register a new runner and receive a token.
#[utoipa::path(
    post,
    path = "/runners/register",
    tag = "Runners",
    request_body(content = RegisterRunnerRequest, description = "Runner registration info"),
    responses(
        (status = 201, description = "Created", body = RegisterRunnerResponse),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "A login session is required to create credentials", body = serde_json::Value),
    ),
)]
pub async fn register(
    State(state): State<AppState>,
    InstanceAdmin(actor_id): InstanceAdmin,
    SudoUser(_session_user): SudoUser,
    headers: HeaderMap,
    Json(req): Json<RegisterRunnerRequest>,
) -> impl IntoResponse {
    let repository_scope = req.repository.trim();
    let Some((owner, repo_name)) = repository_scope.split_once('/') else {
        return AppError::bad_request("repository must use owner/name format").into_response();
    };
    if owner.is_empty()
        || repo_name.is_empty()
        || repo_name.contains('/')
        || owner.trim() != owner
        || repo_name.trim() != repo_name
    {
        return AppError::bad_request("repository must use owner/name format").into_response();
    }
    for (field, value) in [
        ("name", Some(req.name.as_str())),
        ("version", req.version.as_deref()),
        ("os", req.os.as_deref()),
        ("arch", req.arch.as_deref()),
    ] {
        if let Err(error) =
            rg_core::text_limits::check_optional(field, value, rg_core::text_limits::MAX_LINE_CHARS)
        {
            return AppError::from(error).into_response();
        }
    }
    let repository =
        match rg_core::repo::service::find_repo_by_owner_name(&state.db, owner, repo_name).await {
            Ok(Some(repository)) => repository,
            Ok(None) => return AppError::not_found("repository not found").into_response(),
            Err(error) => {
                tracing::error!(
                    repository = repository_scope,
                    error = %format!("{error:#}"),
                    "register runner repository lookup failed"
                );
                return AppError::from(error).into_response();
            }
        };
    let labels_json =
        serde_json::to_string(&req.labels.unwrap_or_default()).unwrap_or_else(|_| "[]".to_string());

    // Before the token exists, per the rule in `access_audit`: a failed name
    // lookup afterwards would leave the widest credential this instance issues
    // with a blank author, and this way it is a 5xx from a request that issued
    // nothing.
    let actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };

    match rg_db::ops::runner_ops::register_runner(
        &state.db,
        Some(actor_id),
        repository.id,
        &req.name,
        &labels_json,
        req.version.as_deref(),
        req.os.as_deref(),
        req.arch.as_deref(),
    )
    .await
    {
        // The only place the plaintext token exists after generation: the row
        // carries its hash, so this response is the operator's one chance to
        // copy it into the runner's config.
        Ok((runner, token)) => {
            record_instance_credential(
                &state,
                &actor,
                "admin.register_runner",
                InstanceResource {
                    kind: "runner",
                    id: runner.id,
                    name: &runner.name,
                },
                &headers,
                runner_details(&runner),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(RegisterRunnerResponse {
                    id: runner.id,
                    token,
                    repository: repository_scope.to_string(),
                    message: "Runner registered successfully".to_string(),
                }),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "register runner failed");
            AppError::from(e).into_response()
        }
    }
}

/// What the journal says about a runner, and what it deliberately leaves out.
///
/// The repository scope and labels are what make the entry worth reading:
/// `repo_id` is the hard credential boundary, while labels select compatible
/// jobs only inside it. An entry naming only the runner would answer "a runner
/// appeared" and not "which repository entrusted this machine with its jobs and
/// secrets", which is the question an incident review is asking.
///
/// Never the token. `register` returns it once and the row keeps only its hash,
/// so the response is the only copy — a journal operators read must not become
/// a second one.
fn runner_details(runner: &rg_db::entities::runner::Model) -> serde_json::Value {
    serde_json::json!({
        "name": runner.name,
        "repo_id": runner.repo_id,
        // The column is JSON text. Rendered as the array it is when it parses,
        // so the entry reads the same way the runner's own configuration does;
        // a value this server did not write stays whatever it is rather than
        // being dropped.
        "labels": serde_json::from_str::<serde_json::Value>(&runner.labels)
            .unwrap_or_else(|_| serde_json::Value::String(runner.labels.clone())),
        "version": runner.version,
        "os": runner.os,
        "arch": runner.arch,
    })
}

/// POST /api/v1/runners/:id/heartbeat
/// Update runner heartbeat (called every 30 seconds).
/// Auth handled by `authenticate_runner` middleware.
#[utoipa::path(
    post,
    path = "/runners/{id}/heartbeat",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("x-plombir-git-runner-jobs" = Option<String>, Header, description = "The jobs the runner holds, `<id>/<attempt>` separated by commas, or `none` (runner protocol 9). A job it does not name ends as lost after 90 seconds without a word about it"),
    ),
    responses(
        (status = 200, description = "Heartbeat recorded", body = HeartbeatResponse),
        (status = 400, description = "`x-plombir-git-runner-jobs` is not a list of jobs", body = serde_json::Value),
        (status = 503, description = "The heartbeat was not recorded: the database is unreachable", body = serde_json::Value),
    ),
)]
pub async fn heartbeat(
    State(_state): State<AppState>,
    // The id is deliberately not bound: this handler answers for a write it
    // does not perform and does not act on the id, and the middleware already
    // logs `runner_id` next to the error itself. Binding it here would enter
    // this route into `global_id_anchor_guard`'s census — the denominator of a
    // plan about handlers that *act* on an instance-wide id — for a log line.
    Path(_runner_id): Path<i64>,
    refresh: Option<Extension<HeartbeatRefresh>>,
) -> impl IntoResponse {
    // The write itself is `authenticate_runner`'s — every authenticated runner
    // request refreshes `last_seen_at`, so doing it again here would be a second
    // write for the same fact. What this handler owns is the *answer*: this is
    // the one route whose entire purpose is that write, and `{"status":"ok"}`
    // is a statement about it. The middleware records the outcome instead of
    // discarding it, so a refresh that never reached the database cannot be
    // reported as a heartbeat that landed.
    //
    // A missing extension means the middleware did not run at all — the route
    // is mounted behind it, so that is a wiring fault, and answering `200` to it
    // would be the same lie by another route.
    match refresh.map(|Extension(refresh)| refresh) {
        Some(HeartbeatRefresh::Persisted) => (
            StatusCode::OK,
            Json(HeartbeatResponse {
                status: "ok".to_string(),
                server_time: chrono::Utc::now().to_rfc3339(),
            }),
        )
            .into_response(),
        // Already logged with its full context by the middleware; the runner
        // gets the classification, not the database's words.
        Some(HeartbeatRefresh::Unavailable) => {
            AppError::service_unavailable("runner heartbeat was not recorded").into_response()
        }
        Some(HeartbeatRefresh::Failed) => {
            AppError::internal("runner heartbeat was not recorded").into_response()
        }
        // The middleware always writes on this route; a skipped write here is
        // the same wiring fault as a missing extension, and `200` would claim
        // a write nobody made.
        Some(HeartbeatRefresh::Recent) => {
            AppError::internal("runner heartbeat route skipped its write").into_response()
        }
        None => {
            AppError::internal("runner heartbeat route reached without the runner-auth middleware")
                .into_response()
        }
    }
}

/// POST /api/v1/runners/:id/deregister
/// A runner announces it is stopping, and is marked `offline`. A job it never
/// started goes back to the queue. So does one it names, for it names none it
/// has begun to run; a running one it does not name was an earlier process's,
/// and is not run again. A runner that names nothing, below protocol 9, does not
/// say how far its running jobs got: they end as `failed`. The registration and
/// its token survive, so the same runner may come back with the same config —
/// the path keeps its old name because every runner already in the field calls
/// it on `SIGTERM`.
/// Auth handled by `authenticate_runner` middleware.
#[utoipa::path(
    post,
    path = "/runners/{id}/deregister",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("x-plombir-git-runner-jobs" = Option<String>, Header, description = "The jobs the runner holds, `<id>/<attempt>` separated by commas, or `none` (runner protocol 9). A job it does not name ends as lost after 90 seconds without a word about it"),
    ),
    responses(
        (status = 200, description = "Runner is offline and its registration is kept. The jobs it had not started are back in the queue; a running job of a runner that does not name its jobs has failed"),
        (status = 400, description = "`x-plombir-git-runner-jobs` is not a list of jobs", body = serde_json::Value),
        (status = 404, description = "Runner not found"),
    ),
)]
pub async fn deregister(
    State(state): State<AppState>,
    Path(runner_id): Path<i64>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // A stop is not a revocation. This route used to delete the runner row, and
    // the token hash with it: the runner calls it on every `SIGTERM`, so a unit
    // restart or a host reboot left a process holding a token nobody knew, and
    // every poll after it was a `401` until an administrator re-registered the
    // machine (card_ffdc32984243). Only `DELETE /admin/runners/{id}` forgets a
    // runner now, and it is the one that journals the revoked credential.
    //
    // Releasing the jobs and going offline is one transaction, as in the
    // watchdog's retirement: a failure answers `5xx` with nothing half-done,
    // and the runner, which does not retry, leaves the rest to that watchdog.
    let held_for_cleanup = match held_jobs(&headers) {
        Ok(held) => held,
        Err(error) => return error.into_response(),
    };
    let stopped = match &held_for_cleanup {
        Some(held) => {
            rg_db::ops::runner_ops::stop_runner_holding(&state.db, runner_id, &as_named(held)).await
        }
        None => rg_db::ops::runner_ops::stop_runner(&state.db, runner_id).await,
    };
    match stopped {
        Ok(Some(ended)) => {
            settle_ended_jobs(&state, ended).await;
            if let Some(held) = held_for_cleanup {
                for job in held {
                    rg_core::artifact::purge_expired_job_artifacts(
                        &state.db,
                        &*state.blob_storage,
                        &state.repo_root,
                        job.id,
                    )
                    .await;
                }
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({"status": "offline"})),
            )
                .into_response()
        }
        // The API envelope, not a bare `{"error": "..."}`: that older shape
        // carries no `error.code` to branch on (card_7fe0684198fc sweep).
        Ok(None) => AppError::not_found("runner not found").into_response(),
        Err(e) => {
            tracing::error!(runner_id, error = %format!("{e:#}"), "Failed to take a stopping runner offline");
            AppError::from(e).into_response()
        }
    }
}

/// What follows once a runner is gone, and `ended` with it: the same as after a
/// finish of those jobs.
pub(crate) async fn settle_ended_jobs(
    state: &AppState,
    ended: Vec<rg_db::ops::pipeline_ops::EndedJob>,
) {
    for rg_db::ops::pipeline_ops::EndedJob { job, transition } in ended {
        tracing::warn!(
            job_id = job.id,
            runner_id = ?job.runner_id,
            attempt = job.attempt,
            "ended a job with its runner"
        );
        after_job_settled(state, &job, "failed", transition).await;
    }
}

/// What follows once a job was to go back to the queue. Whether it is there.
pub(crate) async fn after_hand_back(
    state: &AppState,
    job_id: i64,
    handed_back: rg_db::ops::pipeline_ops::HandBack,
) -> bool {
    let queued = handed_back.is_queued();
    if queued {
        // Round 3 M4: immediately retire expired artifacts from the interrupted
        // attempt so repository quota is freed before the next attempt starts.
        rg_core::artifact::purge_expired_job_artifacts(
            &state.db,
            &*state.blob_storage,
            &state.repo_root,
            job_id,
        )
        .await;
    } else if let rg_db::ops::pipeline_ops::HandBack::Ended(ended) = handed_back {
        settle_ended_jobs(state, vec![*ended]).await;
    }
    queued
}

/// End the agent runs whose pipeline is over and which were not told, and delete
/// their tokens now, rather than at the next agent run pass
/// (card_4e61d764c20c). Logged, never the caller's failure: that pass does the
/// same a minute later.
pub(crate) async fn settle_lost_agent_runs(state: &AppState) {
    match rg_core::agent::run::settle_runs_of_settled_pipelines(&state.db_pools(), &state.repo_root)
        .await
    {
        Ok(0) => {}
        Ok(ended) => tracing::info!(ended, "ended the agent runs whose pipeline was over"),
        Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "agent runs whose pipeline is over could not be ended now; the next agent run pass ends them"
        ),
    }
}

/// How long nothing has to be heard of a job before one its runner does not name
/// is taken for lost. The runner names what it holds every 30 seconds; the rest
/// is for what is on its way: a job handed out in an answer the runner has not
/// read yet, a report the server has not.
const LOST_JOB_SILENCE: chrono::Duration = chrono::Duration::seconds(90);

/// What the log of a job says that ended because its runner does not name it.
const JOB_NOT_HELD_NOTICE: &str = "[plombir-git] This job was ended: the runner no longer has \
this job. It was killed or restarted while the job ran, or its last report never arrived. How far \
the job got is unknown, so it is not run again by itself.";

/// What the log of a job says whose runner stopped answering.
const RUNNER_SILENT_NOTICE: &str =
    "[plombir-git] This job was ended: its runner stopped answering \
while the job ran. How far the job got is unknown, so it is not run again by itself.";

/// The jobs a runner says it holds; `None` for one below protocol 9
/// (`rg_process::ci_steps::HELD_JOBS_PROTOCOL`), which says nothing.
fn held_jobs(headers: &HeaderMap) -> Result<Option<Vec<rg_core::ci::ClaimedJob>>, AppError> {
    let Some(value) = headers.get(rg_core::ci::HELD_JOBS_HEADER) else {
        return Ok(None);
    };
    let jobs = match value.to_str() {
        Ok(text) => rg_core::ci::parse_held_jobs(text),
        Err(_) => None,
    };
    jobs.map(Some).ok_or_else(|| {
        AppError::bad_request(format!(
            "{} is `none`, or `<job id>/<attempt>` separated by commas",
            rg_core::ci::HELD_JOBS_HEADER
        ))
    })
}

/// `jobs` as the database operations take them.
fn as_named(jobs: &[rg_core::ci::ClaimedJob]) -> Vec<(i64, Option<i64>)> {
    jobs.iter().map(|job| (job.id, job.attempt)).collect()
}

/// End what the runner was given and, by its own word, does not have: the
/// process that had it was killed, or never read the answer that handed the job
/// out. Logged, never the request's failure: the next one asks again.
///
/// A task of its own: the request may be a poll, which is dropped with its
/// connection, and a job that has ended is announced once, by whoever ended it.
async fn settle_jobs_not_held(state: &AppState, runner_id: i64, held: &[rg_core::ci::ClaimedJob]) {
    let silent_since = chrono::Utc::now().naive_utc() - LOST_JOB_SILENCE;
    let silent = match rg_db::ops::pipeline_ops::open_jobs_of_runner(
        &state.db,
        runner_id,
        Some(silent_since),
    )
    .await
    {
        Ok(silent) => silent,
        Err(error) => {
            tracing::error!(runner_id, error = %format!("{error:#}"), "the jobs of a runner could not be compared with the ones it holds");
            return;
        }
    };
    let lost: Vec<_> = silent
        .into_iter()
        .filter(|job| !held.iter().any(|held| held.is(job.id, job.attempt)))
        .collect();
    if lost.is_empty() {
        return;
    }
    let server = state.clone();
    let settled = state.tracked_ref_operation(async move {
        settle_jobs_of_no_runner(&server, runner_id, &lost).await;
        Ok(())
    });
    if let Err(error) = settled.await {
        tracing::error!(runner_id, error = %format!("{error:#}"), "the jobs a runner does not hold could not be settled");
    }
}

/// End the `running` jobs among `lost` and put the others back in the queue.
async fn settle_jobs_of_no_runner(
    state: &AppState,
    runner_id: i64,
    lost: &[rg_db::entities::pipeline_job::Model],
) {
    for job in lost {
        if job.status == "running" {
            end_lost_job(state, job, JOB_NOT_HELD_NOTICE).await;
            continue;
        }
        match rg_db::ops::pipeline_ops::hand_back_unstarted_job(&state.db, job).await {
            Ok(handed_back) => {
                if after_hand_back(state, job.id, handed_back).await {
                    tracing::info!(
                        runner_id,
                        job_id = job.id,
                        "a job its runner never heard of is back in the queue"
                    );
                }
            }
            Err(error) => {
                tracing::error!(runner_id, job_id = job.id, error = %format!("{error:#}"), "a job its runner never heard of could not be handed back");
            }
        }
    }
}

/// End what a runner that stopped answering had started; `last_word` is when it
/// was last seen. Whether nothing of it is left running: `false` when a job could
/// not be ended, or it or the runner was heard of since, and the runner is to be
/// looked at again.
pub(crate) async fn end_jobs_of_silent_runner(
    state: &AppState,
    runner_id: i64,
    last_word: chrono::DateTime<chrono::Utc>,
) -> bool {
    let open = match rg_db::ops::pipeline_ops::open_jobs_of_runner(&state.db, runner_id, None).await
    {
        Ok(open) => open,
        Err(error) => {
            tracing::error!(runner_id, error = %format!("{error:#}"), "the jobs of a silent runner could not be read");
            return false;
        }
    };
    let mut all = true;
    for job in open.iter().filter(|job| job.status == "running") {
        let ended = rg_db::ops::pipeline_ops::fail_job_of_silent_runner(
            &state.db,
            job,
            RUNNER_SILENT_NOTICE,
            last_word,
        );
        all &= lost_job_ended(state, job, ended.await).await;
    }
    all
}

/// [`rg_db::ops::pipeline_ops::fail_lost_job`] with everything a finish of the
/// job would have set off. Whether the job was ended.
async fn end_lost_job(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    reason: &str,
) -> bool {
    let ended = rg_db::ops::pipeline_ops::fail_lost_job(&state.db, job, reason).await;
    lost_job_ended(state, job, ended).await
}

/// What follows `ended`, the answer to ending a job its runner lost. Whether it
/// was ended.
async fn lost_job_ended(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    ended: anyhow::Result<Option<rg_db::ops::pipeline_ops::FinishRunnerJobTransition>>,
) -> bool {
    let transition = match ended {
        Ok(Some(transition)) => transition,
        Ok(None) => return false,
        Err(error) => {
            tracing::error!(job_id = job.id, runner_id = ?job.runner_id, error = %format!("{error:#}"), "a job its runner lost could not be ended");
            return false;
        }
    };
    tracing::warn!(
        job_id = job.id,
        runner_id = ?job.runner_id,
        attempt = job.attempt,
        "ended a job its runner lost"
    );
    after_job_settled(state, job, "failed", transition).await;
    true
}

/// End a job of a runner that nothing was heard of for as long as the stuck-job
/// sweep waits. A runner that is there would have named it, or refreshed it.
pub(crate) async fn end_stuck_runner_job(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
) {
    end_lost_job(state, job, JOB_NOT_HELD_NOTICE).await;
}

/// What follows once the end of `job` is committed.
async fn after_job_settled(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    status: &str,
    transition: rg_db::ops::pipeline_ops::FinishRunnerJobTransition,
) {
    // The job is over, so whatever it staged and never published is over too.
    // A staged archive is an artifact-sized file that no row names and no
    // retention sweep walks — retention reads rows — so a runner that died
    // between staging and publishing would otherwise leave one behind for good.
    crate::api::artifacts::discard_job_staging(state, job.id).await;
    // So is its live log, and what masks one takes memory.
    state.live_job_logs.forget(job.id);

    if let Some(pipeline) = transition.completed_pipeline {
        pipeline_finished(state, &pipeline, transition.pipeline_completed_now).await;
    } else if let Some(repo_id) = job.repo_id {
        // What is left may only wait to be skipped, and no runner may ask for
        // work again: the pipeline ends here, not with the next poll. Asked of a
        // repeated finish too, for the server may have gone down before it did.
        settle_reached_jobs(state, repo_id).await;
        pipeline_may_wait(state, job.stage_id).await;
    }

    // Metrics: job left the running set — count its outcome and, if we know when
    // it started, its execution duration. This is deliberately after roll-up:
    // a failed roll-up makes the runner retry `finish`, and recording before it
    // would count the same job once per retry.
    let job_duration = job
        .started_at
        .and_then(|started| (chrono::Utc::now().naive_utc() - started).to_std().ok());
    if transition.job_completed_now {
        crate::metrics::recorder::ci_job_finished(status, job_duration);
    }
}

/// GET /api/v1/runners/:id/jobs/poll?timeout=30
/// Long-polling endpoint for runners to fetch jobs.
/// Auth handled by `authenticate_runner` middleware.
#[utoipa::path(
    get,
    path = "/runners/{id}/jobs/poll",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("timeout" = Option<u64>, Query, description = "Poll timeout in seconds (default: 30, max: 300)"),
        ("x-plombir-git-runner-jobs" = Option<String>, Header, description = "The jobs the runner holds, `<id>/<attempt>` separated by commas, or `none` (runner protocol 9). A job it does not name ends as lost after 90 seconds without a word about it"),
        ("x-plombir-git-runner-containers-only" = Option<String>, Header, description = "`true` from a runner that runs jobs only in containers. It is not handed a job without an `image:`; the job waits, and its log says why"),
        ("x-plombir-git-runner-image-labels" = Option<String>, Header, description = "A JSON list of the labels the runner has an image for. A runner that runs jobs only in containers is handed a job without an `image:` that asks for one of them"),
    ),
    responses(
        (status = 200, description = "Job assigned", body = PollJobResponse),
        (status = 204, description = "No job available: the time is up, or the runner was stopped meanwhile"),
        (status = 400, description = "`x-plombir-git-runner-jobs` is not a list of jobs", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 426, description = "The jobs waiting for this runner need a newer runner protocol than its header names: steps, services, scoped secrets, an action's files, an egress proxy, or outputs put into fields as text. The error names the first one and what it needs", body = serde_json::Value),
    ),
)]
pub async fn poll_job(
    State(state): State<AppState>,
    Path(runner_id): Path<i64>,
    Query(query): Query<PollJobQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let timeout_secs = query.timeout.unwrap_or(30).min(300);
    let protocol = runner_protocol(&headers);
    let confines_egress = confines_egress(protocol);
    let containers_only = headers
        .get(rg_core::ci::CONTAINERS_ONLY_HEADER)
        .is_some_and(|value| value.as_bytes().trim_ascii() == b"true");
    let image_labels = headers
        .get(rg_core::ci::IMAGE_LABELS_HEADER)
        .map(|labels| rg_core::ci::parse_image_labels(labels.as_bytes()))
        .unwrap_or_default();

    // How long the runner waits for a job to turn up and be prepared. A claim
    // that has begun is not cut short: its transaction may have been committed
    // by then, and the job would be the runner's without the runner knowing.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let nothing = || {
        tracing::debug!(
            runner_id,
            timeout_secs,
            "poll_job: long-poll elapsed without an available job"
        );
        (StatusCode::NO_CONTENT, Json(serde_json::json!({}))).into_response()
    };
    let polled: Result<_, Response> = async {
        let names_its_jobs = headers.contains_key(rg_core::ci::HELD_JOBS_HEADER);
        let (runner_repo_id, runner_labels, runner_name) =
            tokio::time::timeout_at(deadline, poll_scope(&state, runner_id, names_its_jobs))
                .await
                .map_err(|_elapsed| nothing())??;
        let runner = PollingRunner {
            id: runner_id,
            name: &runner_name,
            repo_id: runner_repo_id,
            labels: &runner_labels,
            protocol,
            containers_only,
            image_labels: &image_labels,
        };
        let mut told = std::collections::HashSet::new();

        loop {
            let prepare = async {
                loop {
                    still_asks(&state, runner_id).await?;
                    // A matrix that reads a needed job's outputs becomes its variants
                    // once its stage may run, and a job that needs others is decided
                    // then; only after that is there something to hand out.
                    settle_reached_jobs(&state, runner_repo_id).await;
                    if containers_only {
                        say_which_jobs_need_a_host(&state, &runner, &mut told).await;
                    }
                    match crate::metrics::time_db(
                        "pipeline.find_pending_job",
                        find_pending_job(&state, &runner),
                    )
                    .await
                    {
                        Ok(rg_db::ops::pipeline_ops::PendingPick::NeedsSteps(job)) => {
                            return Err(steps_protocol_refusal(runner_id, &job));
                        }
                        Ok(rg_db::ops::pipeline_ops::PendingPick::Job(job)) => {
                            let job = runnable_from(&state, job, &runner).await?;
                            if fail_what_reads_too_much(&state, &job, protocol).await? {
                                continue;
                            }
                            let (resp, encrypted_mask, run_token) =
                                prepare_dispatch(&state, runner_id, protocol, job.clone()).await?;
                            // A runner that cannot hold an agent run's job to its
                            // allowlist would run it with an open network. It is here
                            // when nothing it could run is behind ([`runnable_from`]).
                            if resp.egress.is_some() && !confines_egress {
                                return Err(egress_protocol_refusal(runner_id, &job));
                            }
                            return Ok((job, resp, encrypted_mask, run_token));
                        }
                        Ok(rg_db::ops::pipeline_ops::PendingPick::Nothing) => {
                            // No job yet — wait and retry
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        }
                        Err(e) => {
                            // H-05: Log the full error, return sanitized response
                            tracing::error!(error = %format!("{e:#}"), "[poll_job] database error while finding pending job");
                            return Err(AppError::from(e).into_response());
                        }
                    }
                }
            };
            let (job, resp, encrypted_mask, run_token) = tokio::time::timeout_at(deadline, prepare)
                .await
                .map_err(|_elapsed| nothing())??;
            // Everything the response needs is prepared before the claim, and this
            // is the last await before the body is returned: a request that is
            // dropped later than here has already been answered.
            if claim_dispatched_job(&state, runner_id, job, encrypted_mask, run_token).await? {
                return Ok((StatusCode::OK, Json(resp)));
            }
        }
    }
    .await;

    match polled {
        Ok(resp) => resp.into_response(),
        Err(resp) => resp,
    }
}

/// What a pipeline that a runner-side transition settled is owed:
/// `completed_now` is whether this transition is the one that settled it.
async fn pipeline_finished(
    state: &AppState,
    pipeline: &rg_db::entities::pipeline::Model,
    completed_now: bool,
) {
    if rg_core::ci::moves_waiting_merges(pipeline) {
        // The graph is committed before success follow-ups can move refs
        // or spawn new work. Re-running this hook remains guarded by the
        // merge/queue operations it evaluates.
        state
            .evaluate_merges_and_spawn_hooks(pipeline.repo_id, &pipeline.commit_sha, None)
            .await;
    }
    if completed_now {
        crate::metrics::recorder::ci_pipeline_finished(&pipeline.status);
        if let Err(error) =
            rg_core::agent::run::pipeline_settled(&state.db_pools(), &state.repo_root, pipeline.id)
                .await
        {
            tracing::error!(pipeline_id = pipeline.id, error = %format!("{error:#}"), "an agent run's outcome could not be recorded; recovery will retry");
        }
        if let Err(hook_error) = rg_core::webhook::service::trigger_ci_status(
            &state.db_pools(),
            pipeline.repo_id,
            pipeline.id,
            &pipeline.status,
        )
        .await
        {
            tracing::warn!(pipeline_id = pipeline.id, error = %hook_error, "failed to trigger CI webhook");
        }
        if pipeline.status == "failed" {
            rg_core::notification::thread::notify_ci_failed(&state.db_pools(), pipeline.id);
        }
    }
}

/// Expand every matrix and decide every held job of `repo_id` whose stage was
/// reached, and again while that reaches another stage: a job skipped here may
/// be the last one the next stage waits for. Returns the jobs that could not be
/// settled; they stay as they are, for the next poll or
/// [`settle_jobs_without_a_poll`].
async fn settle_reached_jobs(state: &AppState, repo_id: i64) -> SettleRound {
    let mut round = SettleRound::default();
    loop {
        let before = round.seen.len();
        expand_ready_matrices(state, repo_id, &mut round).await;
        decide_ready_conditions(state, repo_id, &mut round).await;
        if round.seen.len() == before {
            return round;
        }
    }
}

/// What came of settling the reached jobs of one repository.
#[derive(Default)]
struct SettleRound {
    /// Every job that was tried, by its id. Each is tried once.
    seen: std::collections::HashSet<i64>,
    unsettled: Vec<UnsettledJob>,
    /// The database did not say which jobs there are, so one that is not
    /// `unsettled` may be so all the same.
    unlisted: bool,
}

/// A job the server could neither run nor skip, and why not.
struct UnsettledJob {
    job: rg_db::entities::pipeline_job::Model,
    error: anyhow::Error,
}

/// How long the server tries to settle one job before the job fails.
pub const UNSETTLED_JOB_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The jobs that could not be settled, by their id. Kept by the pass that asks,
/// so the time starts anew with the server.
pub type UnsettledJobs = std::collections::HashMap<i64, UnsettledFor>;

/// How long one job could not be settled for a reason of its own.
///
/// Only the time between two passes that both found that reason counts. While
/// the database fails nothing is known of the job, which may be a sound one.
pub struct UnsettledFor {
    repo_id: i64,
    counted: std::time::Duration,
    /// When the last pass found the reason. `None` if the database failed since.
    found: Option<tokio::time::Instant>,
}

impl UnsettledFor {
    /// Keep the time that has been counted, and count none until the next pass
    /// that finds the reason.
    fn pause(mut self) -> Self {
        self.found = None;
        self
    }
}

/// Settle what runners' polls and finishes left, on a server whose jobs run on
/// external runners: the last job of a pipeline may have ended while a job after
/// it could not be decided, and no runner may ever ask for work again. A job
/// that cannot be settled for `deadline` fails, with the reason in its log, so
/// that its pipeline ends. An error of the database is no such reason, however
/// long it lasts.
pub async fn settle_jobs_without_a_poll(
    state: &AppState,
    known: &mut UnsettledJobs,
    deadline: std::time::Duration,
) {
    if !state.external_runners {
        // The embedded runner settles them as it walks its pipeline.
        return;
    }
    let mut before = std::mem::take(known);
    let repositories = match rg_db::ops::pipeline_condition_ops::repositories_with_deferred_jobs(
        &state.db,
    )
    .await
    {
        Ok(repositories) => repositories,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "Runner watchdog: failed to look for jobs that wait to be decided");
            known.extend(before.into_iter().map(|(id, job)| (id, job.pause())));
            return;
        }
    };
    for repo_id in repositories {
        let round = settle_reached_jobs(state, repo_id).await;
        let mut failed_one = false;
        for unsettled in round.unsettled {
            let job_id = unsettled.job.id;
            let earlier = before.remove(&job_id);
            if rg_db::is_database_error(&unsettled.error) {
                known.extend(earlier.map(|job| (job_id, job.pause())));
                continue;
            }
            let now = tokio::time::Instant::now();
            let Some(mut job) = earlier else {
                known.insert(
                    job_id,
                    UnsettledFor {
                        repo_id,
                        counted: std::time::Duration::ZERO,
                        found: Some(now),
                    },
                );
                continue;
            };
            job.counted += job
                .found
                .map_or(std::time::Duration::ZERO, |last| now - last);
            job.found = Some(now);
            if job.counted >= deadline && fail_unsettled_job(state, unsettled, job.counted).await {
                failed_one = true;
            } else {
                known.insert(job_id, job);
            }
        }
        if round.unlisted {
            known.extend(
                before
                    .extract_if(|_, job| job.repo_id == repo_id)
                    .map(|(id, job)| (id, job.pause())),
            );
        }
        if failed_one {
            // The failure may have reached another stage, whose jobs are to be
            // skipped, or to run after it.
            settle_reached_jobs(state, repo_id).await;
        }
    }
}

/// Fail a job that could not be settled `for_long`. Whether it is over.
async fn fail_unsettled_job(
    state: &AppState,
    unsettled: UnsettledJob,
    for_long: std::time::Duration,
) -> bool {
    let UnsettledJob { job, error } = unsettled;
    let job_id = job.id;
    // The whole chain is in the server's log; it may name what is not for
    // everybody who can read the job.
    let log = format!(
        "[plombir-git] This job was ended: for {} minutes the server could not decide whether it \
         runs, or with which matrix. The last error was: {error}\n",
        for_long.as_secs() / 60
    );
    let ending = state.clone();
    let ended = state.tracked_ref_operation(async move {
        let settled =
            rg_db::ops::pipeline_condition_ops::settle_held_job(&ending.db, &job, "failed", &log)
                .await?;
        match settled {
            Some(pipeline) => pipeline_finished(&ending, &pipeline, true).await,
            None => pipeline_may_wait(&ending, job.stage_id).await,
        }
        Ok(())
    });
    match ended.await {
        Ok(()) => {
            tracing::warn!(job_id, "ended a job that could not be decided");
            true
        }
        Err(error) => {
            tracing::error!(job_id, error = %format!("{error:#}"), "a job that could not be decided could not be ended either");
            false
        }
    }
}

/// Let the merge queue look at the pipeline of `stage_id`, if it is one of its
/// own and waits for a person now. Asked after whatever may have been the last
/// thing it had to do before that: nothing more happens to it by itself.
async fn pipeline_may_wait(state: &AppState, stage_id: i64) {
    use rg_db::ops::{pipeline_concurrency_ops, pipeline_ops};

    let found = async {
        let Some(stage) = pipeline_ops::get_stage_by_id(&state.db, stage_id).await? else {
            return Ok(None);
        };
        let Some(pipeline) = pipeline_ops::get_pipeline(&state.db, stage.pipeline_id).await? else {
            return Ok(None);
        };
        let waits = pipeline_ops::is_active_pipeline_work(&pipeline.status)
            && (rg_core::ci::moves_waiting_merges(&pipeline)
                || pipeline_concurrency_ops::is_a_lost_group(&state.db, &pipeline).await?);
        anyhow::Ok(waits.then_some(pipeline))
    };
    match found.await {
        Ok(Some(pipeline)) => {
            state
                .evaluate_merges_and_spawn_hooks(pipeline.repo_id, &pipeline.commit_sha, None)
                .await;
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(
            stage_id,
            error = %format!("{error:#}"),
            "the merge queue was not told whether its pipeline waits; its next regular pass finds out"
        ),
    }
}

/// Expand every matrix of `repo_id` whose stage was reached, but those `round`
/// has seen: one that could not be expanded is tried once a poll and added to
/// the unsettled ones. Each is carried to its
/// end, for the poll that found it may be over in the middle, with a pipeline
/// settled and nobody told. A failure is the
/// expansion's own to report — the placeholder fails with the reason, or the
/// error is logged here — and never the poll's: the runner asked for work,
/// and other jobs may still be there to give it.
async fn expand_ready_matrices(state: &AppState, repo_id: i64, round: &mut SettleRound) {
    let ready = match rg_db::ops::pipeline_matrix_ops::ready_deferred_jobs(&state.db, repo_id).await
    {
        Ok(ready) => ready,
        Err(error) => {
            tracing::error!(repo_id, error = %format!("{error:#}"), "poll_job: deferred matrices could not be listed");
            round.unlisted = true;
            return;
        }
    };
    for placeholder in ready {
        if !round.seen.insert(placeholder.id) {
            continue;
        }
        let job_id = placeholder.id;
        let job = placeholder.clone();
        let polled = state.clone();
        let expanded = state.tracked_ref_operation(async move {
            let settled = polled
                .ci_engine
                .expand_deferred_matrix(&polled.db, &placeholder)
                .await?;
            match settled {
                Some(pipeline) => pipeline_finished(&polled, &pipeline, true).await,
                None => pipeline_may_wait(&polled, placeholder.stage_id).await,
            }
            Ok(())
        });
        if let Err(error) = expanded.await {
            tracing::error!(
                job_id,
                error = %format!("{error:#}"),
                "poll_job: a deferred matrix could not be expanded"
            );
            round.unsettled.push(UnsettledJob { job, error });
        }
    }
}

/// Decide every job of `repo_id` that waits for the jobs it needs and whose
/// stage was reached — run it or skip it. Like [`expand_ready_matrices`], a
/// failure is the decision's own to report and never the poll's.
async fn decide_ready_conditions(state: &AppState, repo_id: i64, round: &mut SettleRound) {
    let ready = match rg_db::ops::pipeline_condition_ops::ready_deferred_conditions(
        &state.db, repo_id,
    )
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            tracing::error!(repo_id, error = %format!("{error:#}"), "poll_job: held jobs could not be listed");
            round.unlisted = true;
            return;
        }
    };
    for held in ready {
        if !round.seen.insert(held.id) {
            continue;
        }
        let job_id = held.id;
        let job = held.clone();
        let polled = state.clone();
        let decided = state.tracked_ref_operation(async move {
            let (owner, name) =
                rg_core::repo::service::repository_identity(&polled.db, repo_id).await?;
            let repo_path = polled.repo_root.join(format!("{owner}/{name}.git"));
            let ended = polled
                .ci_engine
                .decide_deferred_condition(&polled.db, &repo_path, &held)
                .await?;
            for ended in &ended {
                pipeline_finished(&polled, &ended.pipeline, ended.by_its_last_job).await;
            }
            // Of its own pipeline, unless that is among them.
            pipeline_may_wait(&polled, held.stage_id).await;
            Ok(())
        });
        if let Err(error) = decided.await {
            tracing::error!(
                job_id,
                error = %format!("{error:#}"),
                "poll_job: a held job could not be decided"
            );
            round.unsettled.push(UnsettledJob { job, error });
        }
    }
}

/// Whether the polling runner runs a job's steps one by one — it says so with
/// [`rg_core::ci::RUNNER_PROTOCOL_HEADER`].
///
/// A runner built before the step model sends nothing, and would read a job of
/// steps through the fields it knows: it would run the flat `script` as one
/// program, with every step's `continue-on-error`, `timeout-minutes` and
/// `shell` silently gone. So it is never handed one.
///
/// The same number says whether it starts a job's `services:`
/// ([`rg_core::ci::SERVICES_PROTOCOL`]); `0` for a runner that sends none.
fn runner_protocol(headers: &HeaderMap) -> u32 {
    headers
        .get(rg_core::ci::RUNNER_PROTOCOL_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// Whether a runner of `protocol` holds an agent run's job to its network
/// allowlist (ADR-0001 D8).
fn confines_egress(protocol: u32) -> bool {
    protocol >= rg_core::ci::EGRESS_PROTOCOL
}

/// The runner a poll came from.
struct PollingRunner<'a> {
    id: i64,
    name: &'a str,
    repo_id: i64,
    labels: &'a [String],
    protocol: u32,
    /// It runs no job on its own machine ([`rg_core::ci::CONTAINERS_ONLY_HEADER`]).
    containers_only: bool,
    /// The labels it has an image for ([`rg_core::ci::IMAGE_LABELS_HEADER`]).
    image_labels: &'a [String],
}

/// The oldest job `runner` could be handed, before anything but its image and its
/// steps is looked at.
async fn find_pending_job(
    state: &AppState,
    runner: &PollingRunner<'_>,
) -> anyhow::Result<rg_db::ops::pipeline_ops::PendingPick> {
    use rg_db::ops::pipeline_ops::{self, PendingPick};

    if !runner.containers_only {
        return pipeline_ops::find_pending_job_for_runner(
            &state.db,
            runner.repo_id,
            runner.labels,
            runner.protocol >= rg_core::ci::STEPS_PROTOCOL,
        )
        .await;
    }
    let job = pipeline_ops::next_pending_container_job(
        &state.db,
        runner.repo_id,
        runner.labels,
        runner.image_labels,
        0,
        |_| true,
    )
    .await?;
    Ok(job.map_or(PendingPick::Nothing, PendingPick::Job))
}

/// What a job needs that the polling runner is too old for.
#[derive(Clone, Copy, PartialEq)]
enum Lacking {
    Egress,
    Steps,
    Services,
    ScopedSecrets,
    JavascriptActions,
    CompositeFiles,
    TextOutputs,
    Expressions,
    Artifacts,
    Caches,
    BuiltInContinueOnError,
    EventContext,
}

impl Lacking {
    fn refusal(self, runner_id: i64, job: &rg_db::entities::pipeline_job::Model) -> Response {
        match self {
            Self::Egress => egress_protocol_refusal(runner_id, job),
            Self::Steps => steps_protocol_refusal(runner_id, job),
            Self::Services => services_protocol_refusal(runner_id, job),
            Self::ScopedSecrets => scoped_secrets_protocol_refusal(runner_id, job),
            Self::JavascriptActions => javascript_protocol_refusal(runner_id, job),
            Self::CompositeFiles => composite_files_protocol_refusal(runner_id, job),
            Self::TextOutputs => text_outputs_protocol_refusal(runner_id, job),
            Self::Expressions => expressions_protocol_refusal(runner_id, job),
            Self::Artifacts => artifacts_protocol_refusal(runner_id, job),
            Self::Caches => caches_protocol_refusal(runner_id, job),
            Self::BuiltInContinueOnError => (
                StatusCode::UPGRADE_REQUIRED,
                Json(serde_json::json!({
                    "error": format!(
                        "job #{} ({}) uses continue-on-error on a built-in action. Upgrade plombir-git-runner to protocol {} or later.",
                        job.id, job.name, rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL
                    ),
                })),
            )
                .into_response(),
            Self::EventContext => event_protocol_refusal(runner_id, job),
        }
    }

    /// What the log of a waiting job says of it, and the protocol it takes;
    /// `None` for what only the runner's machine is told.
    fn said_in_the_log(self) -> Option<(&'static str, u32)> {
        match self {
            Self::TextOutputs => Some((
                "puts an output of a step or of a needed job into `env:` or `working-directory`",
                rg_core::ci::TEXT_OUTPUTS_PROTOCOL,
            )),
            Self::BuiltInContinueOnError => Some((
                "uses continue-on-error on a built-in action",
                rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL,
            )),
            Self::Expressions => Some((
                "has an `if:` of a step, or an expression, that older runners do not know",
                rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL,
            )),
            Self::Artifacts => Some((
                "downloads artifacts or publishes artifacts between steps",
                rg_core::ci::ARTIFACTS_PROTOCOL,
            )),
            Self::Caches => Some((
                "uses versioned caches, restore-keys, multiple caches, or hashFiles()/runner.os",
                rg_core::ci::CACHES_PROTOCOL,
            )),
            Self::EventContext => Some((
                "has a step or built-in action condition that reads `github.event.*` fields",
                rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL,
            )),
            _ => None,
        }
    }
}

/// What a runner of `protocol` lacks for `job`, read off the job's row and
/// whether it is one of `agent_jobs`, so a job can be passed over before anything
/// is prepared for it. A column that cannot be read lacks nothing:
/// [`prepare_dispatch`] refuses the job.
///
/// Of what came with [`rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL`] a job waits
/// only for expressions that no workflow could have before
/// ([`asks_in_new_words`]). The rest older runners did in their own way in
/// workflows that ran then, and still do; the log of such a job names it
/// ([`StoredJobContext::done_otherwise_by`]).
fn lacking(
    job: &rg_db::entities::pipeline_job::Model,
    protocol: u32,
    agent_jobs: &std::collections::HashSet<i64>,
) -> Option<Lacking> {
    if protocol >= rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL {
        return None;
    }
    if !confines_egress(protocol) && agent_jobs.contains(&job.id) {
        return Some(Lacking::Egress);
    }
    if protocol < rg_core::ci::STEPS_PROTOCOL && job.steps.is_some() {
        return Some(Lacking::Steps);
    }
    let context: StoredJobContext = stored(job.job_context.as_deref());
    if context
        .actions
        .iter()
        .any(|action| action["continue_on_error"] == true)
    {
        return Some(Lacking::BuiltInContinueOnError);
    }
    let steps: Vec<serde_json::Value> = stored(job.steps.as_deref());
    if protocol >= rg_core::ci::CACHES_PROTOCOL {
        return uses_protocol_13_event_conditions(&steps, &context)
            .then_some(Lacking::EventContext);
    }
    let names_a_secret = context
        .secrets
        .iter()
        .flatten()
        .any(|name| !rg_core::ci::is_builtin_ci_variable(name));
    if protocol < rg_core::ci::SERVICES_PROTOCOL && !context.services.is_empty() {
        Some(Lacking::Services)
    } else if protocol < rg_core::ci::SCOPED_SECRETS_PROTOCOL && names_a_secret {
        Some(Lacking::ScopedSecrets)
    } else if protocol < rg_core::ci::JS_ACTIONS_PROTOCOL && runs_javascript_action(&steps) {
        Some(Lacking::JavascriptActions)
    } else if protocol < rg_core::ci::COMPOSITE_FILES_PROTOCOL && runs_composite_with_files(&steps)
    {
        Some(Lacking::CompositeFiles)
    } else if protocol < rg_core::ci::TEXT_OUTPUTS_PROTOCOL
        && puts_an_output_into_a_field(
            &steps,
            context.secrets.as_ref(),
            &stored(job.variables.as_deref()),
        )
    {
        Some(Lacking::TextOutputs)
    } else if protocol < rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL
        && asks_in_new_words(&steps, &context, &stored(job.variables.as_deref()))
    {
        Some(Lacking::Expressions)
    } else if protocol < rg_core::ci::ARTIFACTS_PROTOCOL && uses_protocol_11_artifacts(&context) {
        Some(Lacking::Artifacts)
    } else if job.steps.is_some()
        && (uses_protocol_12_caches(job, &steps, &context)
            || job.cache_key.as_ref().is_some_and(|key| !key.is_ascii()))
    {
        Some(Lacking::Caches)
    } else if uses_protocol_13_event_conditions(&steps, &context) {
        Some(Lacking::EventContext)
    } else {
        None
    }
}

/// Whether the job has a runner-evaluated condition (on a step or built-in
/// action) or cache input expression referencing a protocol-13 `github.event.*`
/// field. Steps that only read `${{ github.event.* }}` in `run:` or `env:` do
/// not require protocol 13 because the server supplies `CI_EVENT_*` in
/// `variables`.
fn uses_protocol_13_event_conditions(
    steps: &[serde_json::Value],
    context: &StoredJobContext,
) -> bool {
    let step_cond = steps.iter().any(|step| {
        step.get("condition")
            .and_then(serde_json::Value::as_str)
            .is_some_and(rg_core::ci::reads_event_context)
    });
    if step_cond {
        return true;
    }
    let template_reads_event = |text: &str| {
        let mut rest = text;
        while let Some(open) = rest.find("${{") {
            let after = &rest[open + 3..];
            let Some(close) = rg_core::ci::end_of_expression(after) else {
                break;
            };
            if rg_core::ci::reads_event_context(after[..close].trim()) {
                return true;
            }
            rest = &after[close + 2..];
        }
        false
    };
    context.actions.iter().any(|action| {
        if action
            .get("condition")
            .and_then(serde_json::Value::as_str)
            .is_some_and(rg_core::ci::reads_event_context)
        {
            return true;
        }
        let does = &action["does"];
        for variant in ["cache_restore", "cache_save"] {
            if let Some(obj) = does.get(variant) {
                if obj
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(&template_reads_event)
                {
                    return true;
                }
                for list_key in ["restore_keys", "paths"] {
                    if obj
                        .get(list_key)
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|items| {
                            items
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .any(&template_reads_event)
                        })
                    {
                        return true;
                    }
                }
            }
        }
        false
    })
}

fn event_protocol_refusal(runner_id: i64, job: &rg_db::entities::pipeline_job::Model) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job with protocol-13 github.event.* conditions to a runner below protocol {}",
        rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) evaluates `github.event.*` fields in a step or action condition, \
                 which requires runner protocol {}. Upgrade plombir-git-runner; the job waits \
                 for a runner that can run it.",
                job.id, job.name, rg_core::ci::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL
            ),
        })),
    )
        .into_response()
}

/// Whether the job uses in-step artifact upload or download (`BuiltIn::Upload`
/// or `BuiltIn::Download`), which requires [`rg_core::ci::ARTIFACTS_PROTOCOL`].
fn uses_protocol_11_artifacts(context: &StoredJobContext) -> bool {
    context.actions.iter().any(|action| {
        let does = &action["does"];
        does.get("upload").is_some() || does.get("download").is_some()
    })
}

/// Whether the job uses protocol-12 versioned caches (`BuiltIn::CacheRestore` /
/// `BuiltIn::CacheSave`) or `hashFiles(...)` / `runner.os` in step conditions.
fn uses_protocol_12_caches(
    job: &rg_db::entities::pipeline_job::Model,
    steps: &[serde_json::Value],
    context: &StoredJobContext,
) -> bool {
    fn os(text: &str) -> bool {
        text.contains("${RUNNER_OS}")
    }
    fn in_value(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(text) => os(text),
            serde_json::Value::Array(items) => items.iter().any(in_value),
            serde_json::Value::Object(fields) => fields.values().any(in_value),
            _ => false,
        }
    }

    // Only scan fields the runner expands. Event payloads and variable names are data.
    if job.cache_key.as_deref().is_some_and(os)
        || [
            job.variables.as_deref(),
            job.cache_paths.as_deref(),
            job.artifacts.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|json| os(json) && in_value(&stored(Some(json))))
        || context
            .outputs
            .values()
            .chain(context.env_outputs.values())
            .any(|s| os(s))
        || context.services.iter().any(in_value)
        || context.settled_actions.as_ref().is_some_and(|s| {
            s.cache
                .iter()
                .chain(s.artifact.iter())
                .any(|(name, paths)| os(name) || paths.iter().any(|p| os(p)))
        })
    {
        return true;
    }
    let condition = |s: &serde_json::Value| {
        s["condition"].as_str().is_some_and(|expr| {
            rg_core::ci::calls_hash_files(expr) || rg_core::ci::reads_runner_os(expr)
        })
    };
    context.actions.iter().any(|action| {
        let does = &action["does"];
        does.get("cache_restore").is_some()
            || does.get("cache_save").is_some()
            || does["cache"]["key"].as_str().is_some_and(|k| !k.is_ascii())
            || condition(action)
            || in_value(does)
            || in_value(&action["env"])
    }) || steps.iter().any(|step| {
        condition(step)
            || in_value(&step["name"])
            || in_value(&step["run"])
            || in_value(&step["working_directory"])
            || in_value(&step["env"])
    })
}

fn caches_protocol_refusal(runner_id: i64, job: &rg_db::entities::pipeline_job::Model) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job with protocol-12 caches or hashFiles()/runner.os to a runner below protocol {}",
        rg_core::ci::CACHES_PROTOCOL
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) uses versioned caches, restore-keys, multiple caches, or \
                 hashFiles()/runner.os, which requires runner protocol {}. Upgrade \
                 plombir-git-runner; the job waits for a runner that can run it.",
                job.id, job.name, rg_core::ci::CACHES_PROTOCOL
            ),
        })),
    )
        .into_response()
}

fn artifacts_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job with in-step artifact upload/download to a runner below protocol {}",
        rg_core::ci::ARTIFACTS_PROTOCOL
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) downloads artifacts or uploads artifacts between steps, which \
                 requires runner protocol {}. Upgrade plombir-git-runner; the job waits for a \
                 runner that can run it.",
                job.id, job.name, rg_core::ci::ARTIFACTS_PROTOCOL
            ),
        })),
    )
        .into_response()
}

/// A JSON column of a job's row; empty when it is absent or unreadable.
fn stored<T: serde::de::DeserializeOwned + Default>(column: Option<&str>) -> T {
    column
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// How many waiting jobs one poll tells why they wait. Each line is a write, and
/// a poll comes every three seconds: past the first jobs of a long queue the
/// others are explained once their turn is near.
const EXPLAINED_AT_ONCE: usize = 100;

/// `first`, the oldest job `runner` could be handed, or the next one behind it
/// that the runner is new enough for. With none in reach, `426` naming `first`
/// (card_201c1acaec2e), or `first` itself when it is an agent run's. A job passed
/// over says in its log why it waits, where [`Lacking::said_in_the_log`] has it.
async fn runnable_from(
    state: &AppState,
    first: rg_db::entities::pipeline_job::Model,
    runner: &PollingRunner<'_>,
) -> Result<rg_db::entities::pipeline_job::Model, Response> {
    // That a job is an agent run's is in its pipeline, not in its row.
    let agent_jobs = if confines_egress(runner.protocol) {
        Default::default()
    } else {
        rg_db::ops::pipeline_ops::pending_agent_jobs(&state.db, runner.repo_id)
            .await
            .map_err(|error| {
                tracing::error!(
                    runner_id = runner.id,
                    error = %format!("{error:#}"),
                    "poll_job: the waiting jobs of agent runs could not be read"
                );
                AppError::from(error).into_response()
            })?
    };
    let Some(lack) = lacking(&first, runner.protocol, &agent_jobs) else {
        return Ok(first);
    };
    let mut to_explain = Vec::new();
    if let Some(why) = lack.said_in_the_log() {
        to_explain.push((first.id, why));
    }
    let accept = |job: &rg_db::entities::pipeline_job::Model| {
        let lack = lacking(job, runner.protocol, &agent_jobs);
        if let Some(why) = lack.and_then(Lacking::said_in_the_log) {
            if to_explain.len() < EXPLAINED_AT_ONCE {
                to_explain.push((job.id, why));
            }
        }
        lack.is_none()
    };
    let (db, repo_id, labels) = (&state.db, runner.repo_id, runner.labels);
    let next = if runner.containers_only {
        rg_db::ops::pipeline_ops::next_pending_container_job(
            db,
            repo_id,
            labels,
            runner.image_labels,
            first.id,
            accept,
        )
        .await
    } else {
        rg_db::ops::pipeline_ops::next_pending_job(db, repo_id, labels, first.id, accept).await
    };
    for (job_id, why) in to_explain {
        say_why_the_job_waits(state, job_id, why, runner).await;
    }
    match next {
        Ok(Some(job)) => Ok(job),
        // The poll refuses it, once `prepare_dispatch` has settled the job of an
        // attempt that has ended.
        Ok(None) if lack == Lacking::Egress => Ok(first),
        Ok(None) => Err(lack.refusal(runner.id, &first)),
        Err(error) => {
            tracing::error!(
                runner_id = runner.id,
                error = %format!("{error:#}"),
                "poll_job: the jobs behind one the runner is too old for could not be read"
            );
            Err(AppError::from(error).into_response())
        }
    }
}

/// [`steps_protocol_refusal`] for a runner that runs steps but not services:
/// it would run them against a `postgres` that is not there.
fn services_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job with services to a runner that does not start them"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) declares services:, and this runner does not start them: its steps \
                 would run against services that are not there. Upgrade plombir-git-runner; the \
                 job waits for a runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// The `using` of every step of the job that runs with an action's files.
fn action_step_kinds(steps: &[serde_json::Value]) -> impl Iterator<Item = &str> {
    steps.iter().filter_map(|step| {
        step.get("action")
            .filter(|action| !action.is_null())
            .map(|action| action["using"].as_str().unwrap_or_default())
    })
}

/// Whether a step of the job runs a JavaScript action.
fn runs_javascript_action(steps: &[serde_json::Value]) -> bool {
    action_step_kinds(steps).any(|using| using != rg_core::ci::COMPOSITE_ACTION_USING)
}

/// Whether a step of the job is a composite action's that needs the action's
/// files beside it.
fn runs_composite_with_files(steps: &[serde_json::Value]) -> bool {
    action_step_kinds(steps).any(|using| using == rg_core::ci::COMPOSITE_ACTION_USING)
}

/// [`steps_protocol_refusal`] for a runner that does not fetch a composite
/// action's files: it would read such a step as a JavaScript action's and
/// start Node on nothing.
fn composite_files_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job whose composite action needs its files to a runner that does not fetch them"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) runs a composite action that reads its own directory \
                 (github.action_path), and this runner does not fetch an action's files for \
                 it. Upgrade plombir-git-runner; the job waits for a runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// [`steps_protocol_refusal`] for a runner that cannot hold an agent run's
/// job to its network allowlist (ADR-0001 D8): it would run the agent on the
/// daemon's open network.
fn egress_protocol_refusal(runner_id: i64, job: &rg_db::entities::pipeline_job::Model) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused an agent run's job to a runner that cannot confine its network"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) is an agent run, which runs only behind its egress proxy, and this \
                 runner cannot start one. Upgrade plombir-git-runner; the job waits for a \
                 runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// Whether the runner puts what a step or a needed job left into a field whose
/// `${NAME}` references it fills in: a step's `env:` and `working-directory`,
/// or a variable of the job. `run:`, `if:` and the job's `outputs:` take an
/// output too, and nothing is filled in there. `secrets` is `None` for a job
/// that is no Actions job, whose variables hold no expression.
fn puts_an_output_into_a_field(
    steps: &[serde_json::Value],
    secrets: Option<&std::collections::BTreeSet<String>>,
    variables: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let takes = |value: &serde_json::Value| match value.as_str() {
        Some(text) => rg_core::ci::takes_an_output(text),
        None => false,
    };
    let in_a_step = steps.iter().any(|step| {
        takes(&step["working_directory"])
            || step["env"]
                .as_object()
                .is_some_and(|env| env.values().any(takes))
    });
    // A variable whose name is a secret's or the server's own is replaced
    // before the job is handed out.
    let in_a_variable = secrets.is_some_and(|secrets| {
        variables.iter().any(|(name, value)| {
            !secrets.contains(name) && !rg_core::ci::is_builtin_ci_variable(name) && takes(value)
        })
    });
    in_a_step || in_a_variable
}

/// [`steps_protocol_refusal`] for a runner that would read a `${NAME}` in an
/// output as a variable or a secret of the job (card_201c1acaec2e).
fn text_outputs_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job that puts an output into a field to a runner that would fill in the variables it spells"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) puts an output of a step or of a needed job into env: or \
                 working-directory, and this runner would read a ${{NAME}} in it as a variable \
                 of the job. Upgrade plombir-git-runner; the job waits for a runner that can \
                 run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// Whether a step says what no workflow could before
/// [`rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL`], the workflow being refused:
/// an `if:` in words that came with it, or the name of a step or of a needed job
/// in another case than it is declared in, which reads as empty there.
fn asks_in_new_words(
    steps: &[serde_json::Value],
    context: &StoredJobContext,
    variables: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let declared = |ids: Vec<&str>, id: &str| {
        ids.contains(&id) || !ids.iter().any(|known| rg_core::ci::same_name(known, id))
    };
    // `name` is a condition's, or what an expression of a text begins with.
    let is_new = |name: &str| {
        let mut parts = name.split('.');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("steps"), Some(id), Some(_)) => {
                let steps = steps.iter().chain(&context.actions);
                !declared(steps.filter_map(|step| step["id"].as_str()).collect(), id)
            }
            (Some("needs"), Some(id), Some(_)) => {
                !declared(context.needs.keys().map(String::as_str).collect(), id)
            }
            _ => false,
        }
    };
    let in_a_text = |text: &str| {
        text.split("${{ ")
            .skip(1)
            .filter_map(|rest| rest.split_once(" }}"))
            .any(|(name, _)| is_new(name))
    };
    steps.iter().any(|step| {
        let condition = step["condition"].as_str().unwrap_or_default();
        let fields = ["run", "working_directory"].map(|field| step[field].as_str());
        let env = step["env"]
            .as_object()
            .into_iter()
            .flat_map(|env| env.values());
        !rg_core::ci::readable_before(condition)
            || rg_core::ci::names_in_condition(condition)
                .iter()
                .any(|name| is_new(name))
            || fields
                .into_iter()
                .chain(env.map(serde_json::Value::as_str))
                .flatten()
                .any(in_a_text)
    }) || context.outputs.values().any(|text| in_a_text(text))
        || variables
            .values()
            .filter_map(serde_json::Value::as_str)
            .any(in_a_text)
}

/// [`steps_protocol_refusal`] for a runner that does not know the expressions
/// of the job's steps: the step would fail, or read a name as empty.
fn expressions_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job to a runner that does not know the expressions of its steps"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) has an if: of a step, or an expression, that this runner does not \
                 know. Upgrade plombir-git-runner; the job waits for a runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// Tell whoever opens a waiting job which runner was refused it and what to do
/// about it: the refusal itself is read only on the runner's machine.
async fn say_why_the_job_waits(
    state: &AppState,
    job_id: i64,
    (why, takes): (&str, u32),
    runner: &PollingRunner<'_>,
) {
    let PollingRunner {
        id: runner_id,
        name: runner_name,
        protocol,
        ..
    } = *runner;
    let notice = format!(
        "[plombir-git] This job is waiting: runner `{runner_name}` (#{runner_id}) is too old for \
         it. The job {why}, which takes runner protocol {takes}; this runner speaks {protocol}. \
         Upgrade plombir-git-runner on that machine, or let a newer runner take the job."
    );
    say_in_a_waiting_log(state, job_id, runner_id, &notice).await;
}

/// Tell whoever opens a job without an image that `runner`, whose labels it asks
/// for, runs jobs only in containers: with no other runner there the job would
/// wait without a word. `told` are the jobs this poll has told already.
async fn say_which_jobs_need_a_host(
    state: &AppState,
    runner: &PollingRunner<'_>,
    told: &mut std::collections::HashSet<i64>,
) {
    let jobs = match rg_db::ops::pipeline_ops::pending_jobs_without_an_image(
        &state.db,
        runner.repo_id,
        runner.labels,
        runner.image_labels,
        EXPLAINED_AT_ONCE as u64,
    )
    .await
    {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(
                runner_id = runner.id,
                error = %format!("{error:#}"),
                "poll_job: the waiting jobs without an image could not be read"
            );
            return;
        }
    };
    let notice = format!(
        "[plombir-git] This job is waiting: runner `{}` (#{}) does not take it. The job names no \
         container image, and that runner runs jobs only in containers (containers_only). Give \
         the job an `image:` (`container:` in an Actions workflow), let the operator of the \
         runner name an image for a label of the job (label_images), or let a runner that runs \
         jobs on its own machine take it.",
        runner.name, runner.id
    );
    for job_id in jobs {
        if told.insert(job_id) {
            say_in_a_waiting_log(state, job_id, runner.id, &notice).await;
        }
    }
}

/// Write `notice` into the log of a waiting job, which the run replaces, unless it
/// is there: a runner has one thing to say however often it polls. It is at the
/// end, after what an interrupted attempt has left. Never the poll's failure.
async fn say_in_a_waiting_log(state: &AppState, job_id: i64, runner_id: i64, notice: &str) {
    /// More than every runner of a repository has to say here.
    const READ: i64 = 64 * 1024;
    let said = async {
        let slice = |from, limit| {
            rg_db::ops::pipeline_ops::get_job_log_slice(&state.db, job_id, from, limit)
        };
        let end = slice(0, 0).await?.and_then(|log| log.total_length);
        let log = slice((end.unwrap_or(0) - READ).max(0), READ).await?;
        anyhow::Ok(
            log.and_then(|log| log.content)
                .is_some_and(|log| log.contains(notice)),
        )
    }
    .await;
    let written = match said {
        Ok(true) => return,
        Ok(false) => {
            rg_db::ops::pipeline_ops::append_job_log(&state.db, job_id, &format!("{notice}\n"))
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::warn!(
            job_id,
            runner_id,
            error = %format!("{error:#}"),
            "poll_job: could not write into the job's log why it waits"
        );
    }
}

/// [`steps_protocol_refusal`] for a runner that does not run JavaScript
/// actions: it would read such a step as one with an empty `run:`.
fn javascript_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job with a JavaScript action to a runner that does not run them"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) runs a JavaScript action, and this runner does not run them: it \
                 would read the action's step as an empty script. Upgrade plombir-git-runner; \
                 the job waits for a runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// [`steps_protocol_refusal`] for a runner that runs steps and services but
/// would hand every step all the secrets the job names — a downloaded
/// action's steps included.
fn scoped_secrets_protocol_refusal(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job that reads secrets to a runner that does not scope them per step"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) reads secrets, and this runner would give each of them to every \
                 step — the steps of an action it downloads included — instead of only to the \
                 steps that name them. Upgrade plombir-git-runner; the job waits for a runner \
                 that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// What a runner too old for the step model is told when the only work it
/// could take is a job of steps: `426`, naming the job and the remedy, rather
/// than the job half-run or a silence that looks like an empty queue. The job
/// stays `pending` for a runner that can run it.
fn steps_protocol_refusal(runner_id: i64, job: &rg_db::entities::pipeline_job::Model) -> Response {
    tracing::warn!(
        runner_id,
        job_id = job.id,
        "poll_job: refused a job of steps to a runner that does not run steps"
    );
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(serde_json::json!({
            "error": format!(
                "job #{} ({}) runs its Actions steps one by one, and this runner runs a job as one \
                 script: it would ignore every step's continue-on-error, timeout-minutes and \
                 shell. Upgrade plombir-git-runner; the job waits for a runner that can run it.",
                job.id, job.name
            ),
        })),
    )
        .into_response()
}

/// The repository a polling runner serves and the labels it matches jobs by.
///
/// Fetched together: the repository is the runner's immutable capability. A
/// legacy row has no trustworthy scope and is therefore revoked until the
/// operator explicitly re-registers it.
async fn poll_scope(
    state: &AppState,
    runner_id: i64,
    names_its_jobs: bool,
) -> Result<(i64, Vec<String>, String), Response> {
    match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
        Ok(Some(runner)) => {
            let Some(repo_id) = runner.repo_id else {
                return Err(AppError::forbidden(
                    "runner is not repository-scoped; re-register it for owner/repo",
                )
                .into_response());
            };
            // The status is what an administrator reads, and what a claim goes
            // by: a runner that is `offline` is given no job. So a poll that
            // could not write it has nothing to answer with.
            //
            // One that does not name its jobs says by asking that it has none.
            let marked = match runner.status.as_str() {
                "offline" => {
                    rg_db::ops::runner_ops::mark_polling_runner_online(&state.db, runner_id).await
                }
                "busy" if !names_its_jobs => {
                    rg_db::ops::runner_ops::mark_busy_runner_online(&state.db, runner_id).await
                }
                _ => Ok(()),
            };
            marked.map_err(|error| {
                tracing::error!(
                    runner_id,
                    error = %format!("{error:#}"),
                    "poll_job: could not mark the polling runner online"
                );
                AppError::from(error).into_response()
            })?;
            match serde_json::from_str(&runner.labels) {
                Ok(labels) => Ok((repo_id, labels, runner.name)),
                Err(error) => {
                    tracing::error!(
                        runner_id,
                        error = %error,
                        "poll_job: stored runner labels are invalid JSON"
                    );
                    Err(AppError::internal("invalid runner labels").into_response())
                }
            }
        }
        Ok(None) => Err(AppError::not_found("runner not found").into_response()),
        Err(error) => {
            tracing::error!(
                runner_id,
                error = %format!("{error:#}"),
                "poll_job: runner lookup failed"
            );
            Err(AppError::from(error).into_response())
        }
    }
}

/// End a poll whose runner was removed or stopped since it began: `401`, as its
/// next request is answered, or `204`, after which one that is there after all
/// asks again. The claim refuses such a runner too, and that decides; without this
/// the poll would try the same job until its time is up, with the secrets of the
/// repository opened for it each time.
async fn still_asks(state: &AppState, runner_id: i64) -> Result<(), Response> {
    match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
        Ok(Some(runner)) if runner.status == "offline" => {
            Err((StatusCode::NO_CONTENT, Json(serde_json::json!({}))).into_response())
        }
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(AppError::unauthorized("the runner was removed").into_response()),
        Err(error) => {
            tracing::error!(runner_id, error = %format!("{error:#}"), "poll_job: runner lookup failed");
            Err(AppError::from(error).into_response())
        }
    }
}

/// The runner-facing JSON columns of a candidate job, decoded.
struct DecodedJobColumns {
    variables: serde_json::Map<String, serde_json::Value>,
    cache_paths: Option<Vec<String>>,
    artifact_name: Option<String>,
    artifact_paths: Option<Vec<String>>,
}

/// Decode every runner-facing JSON column BEFORE the job is claimed.
///
/// Both used to be decoded after the assignment and with the error thrown
/// away: a corrupt `variables` collapsed into an empty map and a corrupt
/// `cache_paths` into `None`, so the runner got a `200` and started work with
/// its mandatory environment missing and caching silently off — while the row
/// was already `running` and owned by that runner, so no other runner could
/// pick it up either. Refusing here answers 5xx and leaves the row `pending`
/// and unassigned.
///
/// `NULL` still means "this optional column was never set" and keeps its
/// previous meaning; only undecodable text is refused.
fn decode_job_columns(
    job: &rg_db::entities::pipeline_job::Model,
    runner_id: i64,
) -> Result<DecodedJobColumns, AppError> {
    let variables = match job.variables.as_deref() {
        Some(json) => {
            match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json) {
                Ok(variables) => variables,
                Err(error) => {
                    tracing::error!(
                        job_id = job.id,
                        runner_id,
                        error = %error,
                        "poll_job: stored job variables are invalid JSON"
                    );
                    return Err(AppError::internal("invalid job variables"));
                }
            }
        }
        None => serde_json::Map::new(),
    };
    let cache_paths = match job.cache_paths.as_deref() {
        Some(json) => match serde_json::from_str::<Vec<String>>(json) {
            Ok(cache_paths) => Some(cache_paths),
            Err(error) => {
                tracing::error!(
                    job_id = job.id,
                    runner_id,
                    error = %error,
                    "poll_job: stored job cache_paths are invalid JSON"
                );
                return Err(AppError::internal("invalid job cache paths"));
            }
        },
        None => None,
    };
    // Decoded on the same terms as `cache_paths` above, and for a sharper
    // reason: an artifact declaration that collapses into `None` produces a
    // green job that publishes nothing, and the artifact list a user opens
    // afterwards is empty with no failure anywhere to explain it.
    let (artifact_name, artifact_paths) = match job.artifacts.as_deref() {
        Some(json) => match serde_json::from_str::<StoredJobArtifacts>(json) {
            Ok(artifacts) => (Some(artifacts.name), Some(artifacts.paths)),
            Err(error) => {
                tracing::error!(
                    job_id = job.id,
                    runner_id,
                    error = %error,
                    "poll_job: stored job artifacts are invalid JSON"
                );
                return Err(AppError::internal("invalid job artifacts"));
            }
        },
        None => (None, None),
    };
    Ok(DecodedJobColumns {
        variables,
        cache_paths,
        artifact_name,
        artifact_paths,
    })
}

/// The pipeline a candidate job belongs to, through its stage.
async fn candidate_pipeline(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
) -> Result<rg_db::entities::pipeline::Model, Response> {
    let stage = match rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id).await {
        Ok(Some(stage)) => stage,
        Ok(None) => {
            tracing::error!(
                job_id = job.id,
                stage_id = job.stage_id,
                "poll_job: candidate job has no pipeline stage"
            );
            return Err(AppError::internal("candidate job has no pipeline stage").into_response());
        }
        Err(error) => {
            tracing::error!(
                job_id = job.id,
                stage_id = job.stage_id,
                error = %format!("{error:#}"),
                "poll_job: candidate pipeline stage lookup failed"
            );
            return Err(AppError::from(error).into_response());
        }
    };
    let pipeline_id = stage.pipeline_id;
    match rg_db::ops::pipeline_ops::get_pipeline(&state.db, pipeline_id).await {
        Ok(Some(pipeline)) => Ok(pipeline),
        Ok(None) => {
            tracing::error!(
                job_id = job.id,
                stage_id = job.stage_id,
                pipeline_id,
                "poll_job: candidate job has no pipeline"
            );
            Err(AppError::internal("candidate job has no pipeline").into_response())
        }
        Err(error) => {
            tracing::error!(
                job_id = job.id,
                stage_id = job.stage_id,
                pipeline_id,
                error = %format!("{error:#}"),
                "poll_job: candidate pipeline lookup failed"
            );
            Err(AppError::from(error).into_response())
        }
    }
}

/// Lay the server-owned environment over the job's declared variables: the
/// repository's secrets (each one also a value the log mask hides), the
/// built-in `CI_*` variables and the job token — or, for an agent run's job,
/// its model key and its attempt's token instead of any secret. Returns the
/// values to mask, and the run token the claim is to store.
async fn add_server_variables(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    pipeline: &rg_db::entities::pipeline::Model,
    timeout_secs: u64,
    secret_scope: Option<&std::collections::BTreeSet<String>>,
    token_scopes: &str,
    variables: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(Vec<String>, Option<AgentHandOut>), Response> {
    let pipeline_id = pipeline.id;
    for reserved in rg_core::ci::BUILTIN_CI_VARIABLES {
        variables.remove(reserved);
    }
    let mut mask_secrets = Vec::new();
    // An agent run's job is handed none of them (ADR-0001 D5).
    let secrets = if rg_core::ci::receives_ci_secrets(&pipeline.trigger_type) {
        decrypted_repo_secrets(state, pipeline.repo_id, job.environment_id).await
    } else {
        Ok(Vec::new())
    };
    match secrets {
        Ok(secrets) => {
            for (name, value) in secrets {
                mask_secrets.push(value.clone());
                // Stored before the name became the server's own.
                if rg_core::ci::is_builtin_ci_variable(&name) {
                    continue;
                }
                // Masked either way; an Actions job is given only the secrets
                // it names (card_e42a6d0af271).
                if secret_scope.is_none_or(|scope| scope.contains(&name)) {
                    variables.insert(name, serde_json::json!(value));
                }
            }
        }
        Err(error) => {
            tracing::error!(
                pipeline_id,
                error = %format!("{error:#}"),
                "failed to load CI secrets for external runner"
            );
            return Err(AppError::from(error).into_response());
        }
    }
    variables.insert("CI".into(), serde_json::json!("true"));
    variables.insert("PLOMBIR_GIT".into(), serde_json::json!("true"));
    variables.insert("CI_PIPELINE_ID".into(), serde_json::json!(pipeline_id));
    variables.insert(
        "CI_COMMIT_SHA".into(),
        serde_json::json!(pipeline.commit_sha),
    );
    variables.insert("CI_SHA".into(), serde_json::json!(pipeline.commit_sha));
    variables.insert("CI_REF".into(), serde_json::json!(pipeline.ref_name));
    variables.insert(
        "CI_REF_NAME".into(),
        serde_json::json!(rg_core::ci::ref_name_short(&pipeline.ref_name)),
    );
    variables.insert("CI_EVENT".into(), serde_json::json!(pipeline.trigger_type));
    if let Some(cron) = pipeline.schedule_cron.as_deref() {
        variables.insert("CI_EVENT_SCHEDULE".into(), serde_json::json!(cron));
    }
    // Set for every run, `''` outside a pull request — as the embedded runner.
    let (head_ref, base_ref) = rg_core::ci::pull_request_refs(
        &pipeline.trigger_type,
        pipeline.head_branch.as_deref(),
        pipeline.base_branch.as_deref(),
    );
    variables.insert("CI_HEAD_REF".into(), serde_json::json!(head_ref));
    variables.insert("CI_BASE_REF".into(), serde_json::json!(base_ref));
    let (repository_owner, repository_name) =
        match rg_core::repo::service::repository_identity(&state.db, pipeline.repo_id).await {
            Ok(identity) => identity,
            Err(error) => {
                tracing::error!(
                    pipeline_id,
                    error = %format!("{error:#}"),
                    "poll_job: repository identity lookup failed after assignment"
                );
                return Err(AppError::from(error).into_response());
            }
        };
    variables.insert(
        "CI_REPOSITORY".into(),
        serde_json::json!(format!("{repository_owner}/{repository_name}")),
    );
    variables.insert(
        "CI_REPOSITORY_OWNER".into(),
        serde_json::json!(repository_owner),
    );
    // An agent run's job holds its attempt's token and no job token: one
    // would speak for the pipeline's ref (`receives_ci_secrets`).
    let ci_credentials = rg_core::ci::receives_ci_secrets(&pipeline.trigger_type);
    if ci_credentials {
        match rg_core::auth::ci_token::generate_ci_job_token_with_ttl(
            pipeline.repo_id,
            pipeline.id,
            job.id,
            token_scopes,
            &state.jwt_secret,
            rg_core::ci::ci_job_token_ttl_secs(timeout_secs),
        ) {
            Ok(token) => {
                variables.insert("CI_JOB_TOKEN".into(), serde_json::json!(token));
            }
            Err(error) => {
                tracing::error!(
                    job_id = job.id,
                    pipeline_id,
                    error = %format!("{error:#}"),
                    "failed to generate CI job token for external runner"
                );
                return Err(AppError::internal("failed to prepare job environment").into_response());
            }
        }
    }
    // Only a token that may be exchanged there is told where.
    let may_exchange = ci_credentials
        && token_scopes
            .split_whitespace()
            .any(|scope| scope == rg_core::ci::ID_TOKEN_SCOPE);
    if let Some(url) = state.external_url.as_deref().filter(|_| may_exchange) {
        variables.insert(
            "CI_OIDC_TOKEN_URL".into(),
            serde_json::json!(format!(
                "{}/api/v1/ci/oidc/token",
                url.trim_end_matches('/')
            )),
        );
    }
    let run_token = agent_run_variables(state, pipeline, &mut mask_secrets, variables).await?;
    // Last, over everything a repository can store: the `$` of a sealed text
    // is rebuilt from it, by a runner of any protocol.
    variables.insert(
        rg_core::ci::DOLLAR_PLACEHOLDER.into(),
        serde_json::json!("$"),
    );
    Ok((mask_secrets, run_token))
}

/// What an agent run's job takes with it beyond its variables: the attempt
/// token the winning claim stores, and its network policy.
struct AgentHandOut {
    token: rg_core::agent::job::PreparedToken,
    egress: rg_core::agent::egress::EgressPolicy,
}

/// An agent run's model key and attempt token, laid into `variables` and
/// `mask` (ADR-0001 D5, card_47195d097b79). A job whose attempt the run has
/// moved past, or whose run is over, is settled failed with the reason and
/// handed to nobody.
async fn agent_run_variables(
    state: &AppState,
    pipeline: &rg_db::entities::pipeline::Model,
    mask: &mut Vec<String>,
    variables: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<Option<AgentHandOut>, Response> {
    let credentials = rg_core::agent::job::job_credentials(
        &state.db,
        state.agents_enabled,
        &state.encryption_key,
        state.external_url.as_deref(),
        pipeline,
    )
    .await
    .map_err(|error| {
        tracing::error!(
            pipeline_id = pipeline.id,
            error = %format!("{error:#}"),
            "poll_job: the agent run's credentials could not be prepared"
        );
        AppError::from(error).into_response()
    })?;
    match credentials {
        None => Ok(None),
        Some(Ok(credentials)) => {
            for (name, value) in credentials.variables {
                variables.insert(name, serde_json::json!(value));
            }
            mask.extend(credentials.masked);
            Ok(Some(AgentHandOut {
                token: credentials.token,
                egress: credentials.egress,
            }))
        }
        Some(Err(rg_core::agent::job::NotHandedOut(why))) => {
            let log = format!("This agent run job was not started: {why}.");
            let (server, pipeline_id, reason) = (state.clone(), pipeline.id, log.clone());
            // A task of its own: the poll is dropped with its connection.
            let settled = state.tracked_ref_operation(async move {
                use rg_db::ops::pipeline_ops;
                if !pipeline_ops::fail_pipeline_chain(&server.db, pipeline_id, &reason).await? {
                    return Ok(());
                }
                if let Some(ended) = pipeline_ops::get_pipeline(&server.db, pipeline_id).await? {
                    pipeline_finished(&server, &ended, true).await;
                }
                Ok(())
            });
            if let Err(error) = settled.await {
                tracing::error!(pipeline_id = pipeline.id, error = %format!("{error:#}"), "poll_job: a stale agent run job could not be settled");
            }
            Err(AppError::conflict(log).into_response())
        }
    }
}

/// End `job` where a runner of `protocol` would put more of the outputs of other
/// jobs into a step than [`rg_core::ci::reads_too_much_of_needs`] allows — a newer
/// runner counts them itself, and those of the job's own steps with them — or where
/// a call it needs left more than a job may. Whether the job is not to be handed
/// out.
async fn fail_what_reads_too_much(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    protocol: u32,
) -> Result<bool, Response> {
    let context: StoredJobContext = stored(job.job_context.as_deref());
    let counts_itself = protocol >= rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL;
    if context.needs.is_empty() || (counts_itself && context.needed_calls.is_empty()) {
        return Ok(false);
    }
    let read = async {
        let pipeline_id = rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id)
            .await?
            .map(|stage| stage.pipeline_id)
            .unwrap_or_default();
        rg_core::ci::needed_jobs(
            &state.db,
            pipeline_id,
            &context.needs,
            &context.needed_calls,
        )
        .await
    };
    let needs = read
        .await
        .map_err(|error| {
            tracing::error!(job_id = job.id, error = %format!("{error:#}"), "poll_job: the outputs a job reads could not be measured");
            AppError::from(error).into_response()
        })?;
    let steps: Vec<serde_json::Value> = stored(job.steps.as_deref());
    let variables: std::collections::BTreeMap<String, serde_json::Value> =
        stored(job.variables.as_deref());
    let of_the_steps = steps.iter().map(|step| {
        let env = step["env"].as_object().into_iter().flatten();
        [&step["run"], &step["working_directory"]]
            .into_iter()
            .chain(env.map(|(_, value)| value))
            .filter_map(|text| text.as_str())
            .collect::<Vec<_>>()
    });
    let of_the_job = [
        variables
            .values()
            .filter_map(|text| text.as_str())
            .collect(),
        context.outputs.values().map(String::as_str).collect(),
    ];
    let reason = match &needs {
        Err(reason) => Some(reason.clone()),
        Ok(_) if counts_itself => None,
        Ok(needs) => of_the_steps
            .chain(of_the_job)
            .find_map(|texts| rg_core::ci::reads_too_much_of_needs(texts, needs)),
    };
    let Some(reason) = reason else {
        return Ok(false);
    };
    let log = format!("[plombir-git] the job was not started: {reason}\n");
    let (server, waiting) = (state.clone(), job.clone());
    // A task of its own: the poll is dropped with its connection.
    let ended = state.tracked_ref_operation(async move {
        let ended = rg_db::ops::pipeline_ops::fail_waiting_job(&server.db, &waiting, &log).await?;
        if let Some(transition) = ended {
            after_job_settled(&server, &waiting, "failed", transition).await;
        }
        Ok(())
    });
    if let Err(error) = ended.await {
        tracing::error!(job_id = job.id, error = %format!("{error:#}"), "poll_job: a job that reads too much could not be ended");
        return Err(AppError::from(error).into_response());
    }
    Ok(true)
}

/// Everything a runner is handed for `job`, and the sealed log mask the claim
/// records with it — all of it prepared before anything irreversible happens.
async fn prepare_dispatch(
    state: &AppState,
    runner_id: i64,
    protocol: u32,
    job: rg_db::entities::pipeline_job::Model,
) -> Result<
    (
        PollJobResponse,
        String,
        Option<rg_core::agent::job::PreparedToken>,
    ),
    Response,
> {
    let DecodedJobColumns {
        mut variables,
        cache_paths,
        artifact_name,
        artifact_paths,
    } = decode_job_columns(&job, runner_id).map_err(IntoResponse::into_response)?;
    let pipeline = candidate_pipeline(state, &job).await?;
    // One resolution for both the token's lifetime and the deadline the runner
    // is handed, sharing the range the config validator enforces.
    let timeout_secs =
        rg_core::ci::resolve_job_timeout_secs(job.id, job.timeout_seconds, state.job_timeout_secs);
    // The stored context comes first: it says which secrets the job is given.
    let mut context = match job
        .job_context
        .as_deref()
        .map(serde_json::from_str::<StoredJobContext>)
        .transpose()
    {
        Ok(context) => context.unwrap_or_default(),
        Err(error) => {
            tracing::error!(job_id = job.id, runner_id, %error, "poll_job: stored job context is not valid JSON");
            return Err(AppError::internal("invalid stored job context").into_response());
        }
    };
    // A name of the server's own is no secret of the job, whatever is stored
    // under it: a runner keeps what it is told is one from the other steps.
    if let Some(secrets) = &mut context.secrets {
        secrets.retain(|name| !rg_core::ci::is_builtin_ci_variable(name));
    }
    let (mask_secrets, agent) = add_server_variables(
        state,
        &job,
        &pipeline,
        timeout_secs,
        context.secrets.as_ref(),
        context
            .token_scopes
            .as_deref()
            .unwrap_or(rg_core::ci::NATIVE_JOB_TOKEN_SCOPES),
        &mut variables,
    )
    .await?;
    for (name, value) in rg_core::ci::env_vars_from_event(context.event.as_ref()) {
        variables.insert(name.to_string(), serde_json::json!(value));
    }

    let encrypted_mask = match encrypt_job_mask(state, &mask_secrets) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!(job_id = job.id, error = %format!("{error:#}"), "failed to seal runner log mask");
            return Err(AppError::internal("failed to prepare job log mask").into_response());
        }
    };

    // A job of steps whose stored steps this server cannot read is refused
    // before the claim, like every other undecodable runner-facing column: a
    // runner handed `steps: null` would run the flat script instead.
    let mut steps = match job
        .steps
        .as_deref()
        .map(serde_json::from_str::<Vec<serde_json::Value>>)
        .transpose()
    {
        Ok(steps) => steps,
        Err(error) => {
            tracing::error!(
                job_id = job.id,
                runner_id,
                %error,
                "poll_job: stored job steps are not valid JSON"
            );
            return Err(AppError::internal("invalid stored job steps").into_response());
        }
    };
    // What the job reads of the jobs it needs, read now: they ran in earlier
    // stages, which is why this job is the one being handed out.
    let needs = match rg_core::ci::needed_jobs(
        &state.db,
        pipeline.id,
        &context.needs,
        &context.needed_calls,
    )
    .await
    .and_then(|needs| needs.map_err(anyhow::Error::msg))
    {
        Ok(needs) => needs
            .into_iter()
            .map(|(alias, needed)| {
                (
                    alias,
                    serde_json::json!({ "result": needed.result, "outputs": needed.outputs }),
                )
            })
            .collect(),
        Err(error) => {
            tracing::error!(job_id = job.id, runner_id, error = %format!("{error:#}"), "poll_job: needs context failed");
            return Err(AppError::from(error).into_response());
        }
    };
    let mut outputs = context.outputs;
    let mut cache = (job.cache_key, cache_paths);
    let mut artifact = (artifact_name, artifact_paths);
    if protocol >= rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL {
        outputs.extend(context.env_outputs);
        if let Some(settled) = context.settled_actions {
            cache = settled.cache.unzip();
            artifact = settled.artifact.unzip();
        }
    } else {
        // Such a runner refuses a step with a field it does not know. Its script
        // has the variables as the workflow declares them.
        for step in steps.iter_mut().flatten() {
            if let Some(step) = step.as_object_mut() {
                step.remove("reads_env");
            }
        }
    }
    if context
        .actions
        .iter()
        .any(|a| a["does"].get("cache_restore").is_some() || a["does"].get("cache_save").is_some())
    {
        cache = (None, None);
    }
    let (cache_key, cache_paths) = cache;
    let (artifact_name, artifact_paths) = artifact;
    let tool_cache = match rg_core::ci::tool_caches::refs_of_pipeline(&state.db, &pipeline).await {
        Ok(refs) => refs,
        Err(error) => {
            tracing::error!(job_id = job.id, runner_id, error = %format!("{error:#}"), "poll_job: tool cache lookup failed");
            return Err(AppError::from(error).into_response());
        }
    };
    let (tool_cache_ref, tool_cache_default_ref) =
        tool_cache.map(|refs| (refs.own, refs.default)).unzip();
    let resp = PollJobResponse {
        needs,
        tool_cache_ref,
        repository_id: pipeline.repo_id,
        tool_cache_default_ref,
        outputs,
        services: context.services,
        secrets: context.secrets,
        actions: context.actions,
        steps,
        job_id: job.id,
        // What the claim makes of it, which is refused when the job is no longer
        // at the attempt it was read at.
        attempt: job.attempt + 1,
        pipeline_id: pipeline.id,
        stage_id: job.stage_id,
        name: job.name,
        script: job.script.lines().map(|s| s.to_string()).collect(),
        image: job.image,
        // A job whose tags cannot be read was not picked.
        tags: rg_db::ops::pipeline_ops::decode_job_tags(job.tags.as_deref()).unwrap_or_default(),
        variables: Some(serde_json::Value::Object(variables)),
        cache_key,
        cache_paths,
        artifact_name,
        artifact_paths,
        timeout: rg_core::ci::dispatched_job_timeout_secs(timeout_secs),
        egress: agent.as_ref().map(|agent| agent.egress.clone()),
        archive_max_bytes: state.storage_limits.ci_archive_max_bytes,
        event: context.event,
    };
    Ok((resp, encrypted_mask, agent.map(|agent| agent.token)))
}

/// Claim the prepared `job` for `runner_id`: `Ok(false)` when another poller, a
/// cancellation or the end of the runner itself got there first.
///
/// The candidate came from a snapshot, so `assign_job` re-asserts `pending AND
/// runner_id IS NULL` and makes the database choose between a concurrent
/// cancellation or poller. A refused claim needs no backoff: the candidate
/// query can no longer return that row in the same state, or the runner is gone
/// and the poll ends ([`still_asks`]).
///
/// The claim is a task of its own ([`claim_to_its_end`]), for the request is
/// dropped with its connection, and a transaction that is dropped while it is
/// being committed may be committed all the same. The caller answers the runner
/// without another await once this has returned `Ok(true)`.
async fn claim_dispatched_job(
    state: &AppState,
    runner_id: i64,
    job: rg_db::entities::pipeline_job::Model,
    encrypted_mask: String,
    run_token: Option<rg_core::agent::job::PreparedToken>,
) -> Result<bool, Response> {
    let (outcome, claimed) = tokio::sync::oneshot::channel();
    let (answered, answer) = tokio::sync::oneshot::channel();
    let job_id = job.id;
    crate::spawn_in_request_context(
        &state.delivery_tracker,
        claim_to_its_end(
            state.clone(),
            runner_id,
            job,
            encrypted_mask,
            run_token,
            outcome,
            answer,
        ),
    );
    let claimed = claimed
        .await
        .unwrap_or_else(|_dropped| Err(anyhow::anyhow!("the claim of a job was cut short")));
    match claimed {
        Ok(true) => {
            // Nobody listens only if the runtime is being torn down.
            answered.send(()).ok();
            Ok(true)
        }
        Ok(false) => {
            tracing::info!(
                job_id,
                runner_id,
                "poll_job: candidate was claimed or settled, or the runner ended, before it could take it"
            );
            Ok(false)
        }
        Err(error) => {
            tracing::error!(
                job_id,
                runner_id,
                error = %format!("{error:#}"),
                "poll_job: failed to assign job"
            );
            Err(AppError::from(error).into_response())
        }
    }
}

/// Claim `job` for `runner_id`, tell the request the `outcome`, and put the job
/// back in the queue if the request is gone before its `answer`: the runner never
/// hears of that job, and it would wait for the watchdog. One of an agent run is
/// ended instead, as the watchdog would end it, with all that follows.
///
/// Only this hand-out is put back, and only unstarted. An answer that is lost on
/// its way to the runner is the watchdog's.
async fn claim_to_its_end(
    state: AppState,
    runner_id: i64,
    mut job: rg_db::entities::pipeline_job::Model,
    encrypted_mask: String,
    run_token: Option<rg_core::agent::job::PreparedToken>,
    outcome: tokio::sync::oneshot::Sender<anyhow::Result<bool>>,
    answer: tokio::sync::oneshot::Receiver<()>,
) {
    // An agent run's token is written by the claim that wins, in its own
    // transaction: a poller that lost never wrote one (card_47195d097b79).
    let hand_out = run_token
        .as_ref()
        .map(|token| rg_core::agent::job::hand_out(token.clone()));
    let claimed = rg_db::ops::pipeline_ops::assign_job_with_mask_snapshot(
        &state.db,
        &job,
        runner_id,
        &encrypted_mask,
        hand_out.as_deref(),
    )
    .await;
    let is_the_runners = matches!(claimed, Ok(true));
    let told = outcome.send(claimed).is_ok();
    if !is_the_runners || (told && answer.await.is_ok()) {
        return;
    }
    job.runner_id = Some(runner_id);
    job.attempt += 1;
    match rg_db::ops::pipeline_ops::hand_back_unstarted_job(&state.db, &job).await {
        Ok(handed_back) => {
            let queued = after_hand_back(&state, job.id, handed_back).await;
            tracing::info!(
                job_id = job.id,
                runner_id,
                queued,
                "poll_job: the runner left while it was given a job, which is back in the queue \
                 unless it is an agent run's or was changed meanwhile"
            );
        }
        Err(error) => tracing::error!(
            job_id = job.id,
            runner_id,
            error = %format!("{error:#}"),
            "poll_job: the job of a runner that left could not be put back; the watchdog will"
        ),
    }
}

/// POST /api/v1/runners/:id/jobs/:job_id/start
/// Notify server that the runner has started executing a job.
#[utoipa::path(
    post,
    path = "/runners/{id}/jobs/{job_id}/start",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    responses(
        (status = 200, description = "Job started", body = serde_json::Value),
        (status = 401, description = "The runner was removed", body = serde_json::Value),
        (status = 404, description = "Job not found", body = serde_json::Value),
        (status = 409, description = "The job has ended, or the runner was stopped", body = serde_json::Value),
    ),
)]
pub async fn start_job(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let job = match reported_job(&state, runner_id, job_id, &headers).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };

    let now = chrono::Utc::now().naive_utc();
    match rg_db::ops::pipeline_ops::start_runner_job(&state.db, &job, now).await {
        Ok(true) => {
            // Round 3 M4: retire any expired artifacts from an earlier attempt
            // right away so repository quota is freed before steps run.
            rg_core::artifact::purge_expired_job_artifacts(
                &state.db,
                &*state.blob_storage,
                &state.repo_root,
                job_id,
            )
            .await;
        }
        // The job settled while this runner was picking it up — a cancellation,
        // or the watchdog — or the runner itself was removed or stopped. Saying
        // `200` here would tell the runner to go execute work the server has
        // already answered `canceled` for.
        Ok(false) => {
            tracing::info!(
                runner_id,
                job_id,
                "start_job: refused — the job settled, or the runner ended, before it started"
            );
            return match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
                Ok(None) => AppError::unauthorized("the runner was removed").into_response(),
                Ok(Some(_)) => AppError::conflict("job is no longer active").into_response(),
                Err(error) => {
                    tracing::error!(runner_id, error = %format!("{error:#}"), "start_job: runner lookup failed");
                    AppError::from(error).into_response()
                }
            };
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "start_job: the job could not be started");
            return AppError::from(e).into_response();
        }
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response()
}

/// GET /api/v1/runners/:id/jobs/:job_id/status
/// Whether the job a runner is executing is still its to run.
///
/// Cancellation is a write on the server; the work it is meant to stop runs on
/// another machine. Before this route the runner had no way to hear about it
/// while a job executed — `start` was its last question — so a canceled deploy
/// ran on to its timeout, and a `concurrency: cancel-in-progress` group had the
/// old run and its replacement going at once (card_a0377b61860e). The runner
/// asks here on a period while the job runs, and once more before it publishes
/// a cache or an artifact.
///
/// A job that is not this runner's answers `404`, exactly as an unknown id
/// does — see [`assigned_job`].
#[utoipa::path(
    get,
    path = "/runners/{id}/jobs/{job_id}/status",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    responses(
        (status = 200, description = "The job's current status", body = RunnerJobStatusResponse),
        (status = 404, description = "Job not found", body = serde_json::Value),
    ),
)]
pub async fn job_status(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
) -> impl IntoResponse {
    match assigned_job(&state, runner_id, job_id).await {
        Ok(job) => (
            StatusCode::OK,
            Json(RunnerJobStatusResponse {
                job_id,
                active: rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status),
                status: job.status,
            }),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

/// POST /api/v1/runners/:id/jobs/:job_id/log
/// Upload job log. A runner posting its complete final log may request
/// replacement, making retries idempotent; legacy chunk uploads still append.
/// While the job runs, a runner sends its live log as numbered pieces
/// (`x-job-log-seq`), masked here across their borders; a piece already
/// taken is acknowledged and not written again (card_e925c7cedd46).
#[utoipa::path(
    post,
    path = "/runners/{id}/jobs/{job_id}/log",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID"),
        ("x-job-log-seq" = Option<u64>, Header, description = "The number of this piece of the live log, from 0; absent for a whole log or a legacy chunk"),
        ("x-job-log-cut" = Option<String>, Header, description = "Unless it is `false`, this piece of the live log does not follow the one before it: the runner ends the log here and says why. The end of the text before it is dropped when it may be a part of a secret"),
        ("x-job-log-mode" = Option<String>, Header, description = "`replace` for the complete final log, which replaces the live one"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    request_body(
        content = String,
        description = "Log content (plain text), up to 8 MiB per request",
    ),
    responses(
        (status = 200, description = "Log uploaded, or the last live piece taken, sent again (`status: duplicate`)", body = serde_json::Value),
        (status = 400, description = "`x-job-log-seq` is not a piece number", body = serde_json::Value),
        (status = 404, description = "Job not found", body = serde_json::Value),
        (status = 409, description = "The live log takes no more of this attempt (its final log is there, it is at its limit of 8 MiB, or the piece does not follow the last one taken), or a log after the job ended", body = serde_json::Value),
        (status = 413, description = "Log above the 8 MiB per-request ceiling"),
        (status = 503, description = "Too many large logs at once, or the log write queue is full or unavailable; retry the upload"),
    ),
)]
pub async fn upload_log(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    request: Request,
) -> impl IntoResponse {
    let (body, _room) = match body_room::read_report::<String>(request).await {
        Ok(read) => read,
        Err(answer) => return answer,
    };
    let job = match reported_job(&state, runner_id, job_id, &headers).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };

    if let Some(seq) = headers.get(LIVE_LOG_SEQ_HEADER) {
        let seq = seq.to_str().ok().and_then(|seq| seq.parse::<i64>().ok());
        let Some(seq) = seq.filter(|seq| (0..i64::MAX).contains(seq)) else {
            return AppError::bad_request("x-job-log-seq is the piece's number, from 0")
                .into_response();
        };
        // A live piece is the job running: a job the server settled (a
        // cancel, a lost runner's agent job) takes none (409).
        if let Err(error) = refuse_settled_job(runner_id, &job) {
            return error.into_response();
        }
        let cut = headers
            .get(LIVE_LOG_CUT_HEADER)
            .is_some_and(|value| value != "false");
        return upload_live_log_piece(&state, &job, seq, cut, &body).await;
    }

    let replace = headers
        .get("x-job-log-mode")
        .is_some_and(|value| value == "replace");
    // A runner of protocol 9 sends the whole log before it finishes the job. One
    // that comes later is of a job the server ended meanwhile, and would replace
    // the line that says why. From any other runner, what comes after the end is not
    // taken either once there is nothing left to mask it with.
    let whole = replace && headers.contains_key(rg_core::ci::JOB_ATTEMPT_HEADER);
    if whole || job.mask_secrets_encrypted.is_none() {
        if let Err(error) = refuse_settled_job(runner_id, &job) {
            return error.into_response();
        }
    }
    let mut body = match sanitized_runner_log(&state, &job, &body).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if replace {
        let context: StoredJobContext = stored(job.job_context.as_deref());
        let protocol = runner_protocol(&headers);
        if let Some(notice) =
            context.done_otherwise_by(protocol, job.steps.as_deref(), job.artifacts.is_some())
        {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&notice);
        }
    }

    // The final log closes the live one first, under its lock, so no live
    // piece is written after it (`live_job_log`).
    let live = replace.then(|| state.live_job_logs.entry(job_id));
    let mut live = match &live {
        Some(entry) => Some(entry.lock().await),
        None => None,
    };
    if let Some(live) = live.as_mut() {
        if !live.turn_to(job.attempt) {
            return AppError::conflict("the job is running again").into_response();
        }
        live.close();
    }
    let result = if replace {
        state.log_write_queue.replace(job_id, &body).await
    } else {
        state.log_write_queue.write(job_id, &body).await
    };
    drop(live);
    if let Err(error) = result {
        tracing::warn!(job_id, error = %format!("{error:#}"), "failed to persist runner log");
        return log_write_failure_response(error);
    }

    // Broadcast only the server-sanitized log via WebSocket to frontend.
    if replace {
        crate::ws::push_job_log_replaced(&state.notification_hub, job_id, &body).await;
    } else {
        crate::ws::push_job_log(&state.notification_hub, job_id, &body).await;
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response()
}

/// The header that makes a log upload the next piece of a live log
/// (card_e925c7cedd46): its number, from 0.
pub const LIVE_LOG_SEQ_HEADER: &str = "x-job-log-seq";

/// The header of a piece that does not follow the one before it, unless it is
/// `false`: the live log was cut there. What is still held of it is not shown.
pub const LIVE_LOG_CUT_HEADER: &str = "x-job-log-cut";

/// What a live log ends with on a server that does not know what came before.
const LIVE_LOG_WAS_LOST: &str =
    "the live log cannot go on after an interruption; the job goes on, and its log is here when \
     it ends";

/// Take piece `seq` of the live log of `job` (see `crate::live_job_log`), which
/// follows the one before it unless the log was `cut` there.
async fn upload_live_log_piece(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    seq: i64,
    cut: bool,
    text: &str,
) -> Response {
    use crate::live_job_log::{LiveState, Place};
    use rg_db::ops::pipeline_ops::{self, LiveLogPiece};

    let entry = state.live_job_logs.entry(job.id);
    let mut entry = entry.lock().await;
    if !entry.turn_to(job.attempt) {
        return AppError::conflict("the job is running again").into_response();
    }
    let taken = || {
        let body = serde_json::json!({"status": "duplicate"});
        (StatusCode::OK, Json(body)).into_response()
    };
    let refused = || AppError::conflict("the live log does not go on with this piece");
    match entry.place_of(seq) {
        Place::Next => {}
        Place::LastTaken => return taken(),
        Place::Refused => return refused().into_response(),
        Place::Lost => {
            // Another server may have taken it, and its answer was lost.
            return match pipeline_ops::live_log_goes_on_with(
                &state.db,
                job.id,
                job.attempt,
                seq + 1,
            )
            .await
            {
                Ok(true) => taken(),
                Ok(false) => end_live_log(state, job, &mut entry, LIVE_LOG_WAS_LOST).await,
                Err(error) => AppError::from(error).into_response(),
            };
        }
    }
    // The job's secrets are read only for its first piece.
    let mask = match entry.state {
        LiveState::New => match job_mask_secrets(state, job).await {
            Ok(secrets) => Some(rg_core::auth::log_mask::LogMask::new(&secrets)),
            Err(response) => return response,
        },
        _ => None,
    };
    let start = || {
        mask.unwrap_or_else(|| rg_core::auth::log_mask::LogMask::new(&[]))
            .stream()
    };
    let (emitted, stream) = entry.read(text, cut, start);
    let emitted =
        rg_core::auth::ci_token::mask_job_tokens_in_log(&emitted, &state.jwt_secret, job.id);
    if entry.written() + emitted.len() > rg_core::ci::MAX_LIVE_LOG_BYTES {
        return end_live_log(state, job, &mut entry, rg_core::ci::LIVE_LOG_IS_FULL).await;
    }
    let written = state
        .log_write_queue
        .stream(job.id, job.attempt, seq, &emitted)
        .await;
    match written {
        Ok(LiveLogPiece::Written) => entry.take(seq, stream, emitted.len()),
        // Everything before it was read here, so the stream is where it would be.
        Ok(LiveLogPiece::WrittenBefore) => {
            entry.take(seq, stream, emitted.len());
            return taken();
        }
        Ok(LiveLogPiece::Refused) => return refused().into_response(),
        Err(error) => {
            tracing::warn!(job_id = job.id, error = %format!("{error:#}"), "failed to persist a live log piece");
            return log_write_failure_response(error);
        }
    }
    drop(entry);
    if !emitted.is_empty() {
        crate::ws::push_job_log(&state.notification_hub, job.id, &emitted).await;
    }
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response()
}

/// End the live log of `job` with a line that says why, unless it is over. The
/// job goes on, and its whole log comes when it ends.
async fn end_live_log(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    entry: &mut crate::live_job_log::LiveEntry,
    why: &str,
) -> Response {
    match state
        .log_write_queue
        .end_live(job.id, job.attempt, why)
        .await
    {
        Ok(said) => {
            entry.close();
            if let Some(said) = said {
                crate::ws::push_job_log(&state.notification_hub, job.id, &said).await;
            }
            AppError::conflict(why.to_owned()).into_response()
        }
        Err(error) => log_write_failure_response(error),
    }
}

/// One step's report, as a runner sends it.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StepReportRequest {
    /// `running` when the step starts; `success`, `failure`, `skipped` or
    /// `cancelled` when it ends.
    status: String,
    /// What the step counts as for the job; required once it ended.
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    exit_code: Option<i32>,
    /// The step's own log, once it ended. Masked here like the job log.
    #[serde(default)]
    log: Option<String>,
}

const STEP_OUTCOMES: [&str; 4] = ["success", "failure", "skipped", "cancelled"];

/// POST /api/v1/runners/:id/jobs/:job_id/steps/:number
/// Report one step of a job of steps: when it starts, and how it ended.
#[utoipa::path(
    post,
    path = "/runners/{id}/jobs/{job_id}/steps/{number}",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID"),
        ("number" = i32, Path, description = "Step number, from 1"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    request_body = StepReportRequest,
    responses(
        (status = 200, description = "Step recorded", body = serde_json::Value),
        (status = 400, description = "Not a step status this route records", body = serde_json::Value),
        (status = 404, description = "Job not found", body = serde_json::Value),
        (status = 409, description = "The job is no longer running, or has no such step", body = serde_json::Value),
        (status = 413, description = "Report above the 8 MiB per-request ceiling"),
    ),
)]
pub async fn report_step(
    State(state): State<AppState>,
    Path((runner_id, job_id, number)): Path<(i64, i64, i32)>,
    headers: HeaderMap,
    request: Request,
) -> impl IntoResponse {
    let read = body_room::read_report::<Json<StepReportRequest>>(request).await;
    let (Json(report), _room) = match read {
        Ok(read) => read,
        Err(answer) => return answer,
    };
    let job = match reported_job(&state, runner_id, job_id, &headers).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };
    let ended = STEP_OUTCOMES.contains(&report.status.as_str());
    if report.status != "running" && !ended {
        return AppError::bad_request(
            "a step's status is `running`, or one of success, failure, skipped, cancelled",
        )
        .into_response();
    }
    if ended
        && !report
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| STEP_OUTCOMES.contains(&conclusion))
    {
        return AppError::bad_request(
            "a step that ended reports its conclusion: success, failure, skipped or cancelled",
        )
        .into_response();
    }
    // A step report only lands while the job is `running`; once the job has
    // settled, its mask snapshot is already cleared and reading it here would
    // turn a late-step 409 into a 500.
    if job.status != "running" {
        return AppError::conflict("the job is no longer running, or has no such step")
            .into_response();
    }
    let log = match report.log.as_deref() {
        Some(log) if ended => match sanitized_runner_log(&state, &job, log).await {
            Ok(log) => Some(log),
            Err(response) => return response,
        },
        _ => None,
    };
    match rg_db::ops::pipeline_step_ops::report_runner_job_step(
        &state.db,
        &job,
        &rg_db::ops::pipeline_step_ops::StepReport {
            number,
            status: &report.status,
            conclusion: report.conclusion.as_deref().filter(|_| ended),
            exit_code: report.exit_code.filter(|_| ended),
            log: log.as_deref(),
        },
    )
    .await
    {
        Ok(true) => (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response(),
        Ok(false) => {
            AppError::conflict("the job is no longer running, or has no such step").into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

/// Mask a log a runner sent, with every secret the job was issued and every
/// secret it could read now — the same mask `upload_log` applies.
async fn sanitized_runner_log(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    log: &str,
) -> Result<String, Response> {
    Ok(RunnerLogMask::of(state, job).await?.mask(log))
}

/// What all that a runner sends of one job is masked with.
struct RunnerLogMask<'a> {
    secrets: rg_core::auth::log_mask::LogMask,
    jwt_secret: &'a str,
    job_id: i64,
}

impl<'a> RunnerLogMask<'a> {
    async fn of(
        state: &'a AppState,
        job: &rg_db::entities::pipeline_job::Model,
    ) -> Result<Self, Response> {
        Ok(Self {
            secrets: rg_core::auth::log_mask::LogMask::new(&job_mask_secrets(state, job).await?),
            jwt_secret: &state.jwt_secret,
            job_id: job.id,
        })
    }

    fn mask(&self, text: &str) -> String {
        let text =
            rg_core::auth::ci_token::mask_job_tokens_in_log(text, self.jwt_secret, self.job_id);
        self.secrets.mask(&text)
    }
}

/// Every secret the job was issued and every secret it could read now: what a
/// log a runner sent is masked with, whole or live.
async fn job_mask_secrets(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
) -> Result<Vec<String>, Response> {
    let mut secrets = match decrypt_job_mask(state, job) {
        Ok(secrets) => secrets,
        Err(error) => {
            tracing::error!(job_id = job.id, error = %format!("{error:#}"), "failed to load issued secret snapshot while masking runner log");
            return Err(AppError::internal("failed to sanitize job log").into_response());
        }
    };
    match secrets_for_job(state, job.stage_id).await {
        Ok(current) => secrets.extend(current),
        Err(error) => {
            tracing::error!(job_id = job.id, error = %format!("{error:#}"), "failed to load current secrets while masking runner log");
            return Err(AppError::internal("failed to sanitize job log").into_response());
        }
    }
    Ok(secrets)
}

fn log_write_failure_response(
    error: rg_core::ci::log_write_queue::LogWriteError,
) -> axum::response::Response {
    match error {
        rg_core::ci::log_write_queue::LogWriteError::Full
        | rg_core::ci::log_write_queue::LogWriteError::Closed => (
            StatusCode::SERVICE_UNAVAILABLE,
            "log write queue unavailable",
        )
            .into_response(),
        rg_core::ci::log_write_queue::LogWriteError::Persistence(error) => {
            AppError::from(error).into_response()
        }
    }
}

#[cfg(test)]
mod log_queue_failure_tests {
    use super::*;

    #[test]
    fn a_full_queue_is_retryable_instead_of_looking_like_a_saved_log() {
        let response =
            log_write_failure_response(rg_core::ci::log_write_queue::LogWriteError::Full);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

/// Download the files of a JavaScript action one of the job's steps runs.
///
/// Only the runner holding the job, and only an archive one of its steps
/// names: a key is no capability on its own, and an archive another
/// repository's workflow made is not this job's to read.
#[utoipa::path(
    get,
    path = "/runners/{id}/jobs/{job_id}/actions/{key}",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
        ("key" = String, Path, description = "The archive key a step of the job names"),
    ),
    responses(
        (status = 200, description = "Tar archive of the action's directory", content_type = "application/x-tar"),
        (status = 404, description = "Job not assigned to this runner, or no step of it names the key", body = serde_json::Value),
    ),
)]
pub async fn download_action(
    State(state): State<AppState>,
    Path((runner_id, job_id, key)): Path<(i64, i64, String)>,
) -> impl IntoResponse {
    let job = match assigned_job(&state, runner_id, job_id).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };
    let named = key.len() == 64
        && key.bytes().all(|byte| byte.is_ascii_hexdigit())
        && job
            .steps
            .as_deref()
            .and_then(|json| serde_json::from_str::<Vec<serde_json::Value>>(json).ok())
            .is_some_and(|steps| {
                steps.iter().any(|step| {
                    let files = &step["action"]["files"];
                    files["kind"] == "archive" && files["key"] == key.as_str()
                })
            });
    if !named {
        return AppError::not_found("no step of this job runs that action").into_response();
    }
    let path = state
        .repo_root
        .join(rg_core::ci::ACTION_ARCHIVES_DIR)
        .join(format!("{key}.tar"));
    let (file, size) = match crate::http_stream::open_local_file_for_stream(&path).await {
        Ok(pair) => pair,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return AppError::not_found("the action's files are no longer kept").into_response();
        }
        Err(error) => return cache_path_error("action archive", &path, &error).into_response(),
    };
    let content_length = size.to_string();
    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/x-tar"),
            (axum::http::header::CONTENT_LENGTH, content_length.as_str()),
        ],
        crate::http_stream::file_body_with_idle(file, state.http_idle_timeout_secs),
    )
        .into_response()
}

/// Download a tar snapshot of the exact commit assigned to an external job.
#[utoipa::path(
    get,
    path = "/runners/{id}/jobs/{job_id}/workspace",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
    ),
    responses(
        (status = 200, description = "Tar archive of the commit assigned to the job", content_type = "application/x-tar"),
        (status = 404, description = "Job, stage, pipeline or repository not found", body = serde_json::Value),
        (status = 413, description = "The commit is larger than `[ci]` `workspace_max_files` or `workspace_max_mb` allows", body = serde_json::Value),
    ),
)]
pub async fn download_workspace(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
) -> impl IntoResponse {
    let job = match assigned_job(&state, runner_id, job_id).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };
    let stage = match rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id).await {
        Ok(Some(stage)) => stage,
        Ok(None) => return AppError::not_found("pipeline stage not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    let pipeline = match rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id).await
    {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => return AppError::not_found("pipeline not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    let directory = rg_core::repo::reading::hold_directory_of_for_request(
        &state.db,
        &state.repo_root,
        pipeline.repo_id,
    );
    let directory = match directory.await {
        Ok(directory) => directory,
        Err(error) => return AppError::from(error).into_response(),
    };
    let repo_path = directory.path().to_path_buf();
    let commit_sha = pipeline.commit_sha.clone();

    // Before the first byte: past it, the only refusal is a tar that breaks off.
    let measured = {
        let (repo_path, commit_sha) = (repo_path.clone(), commit_sha.clone());
        let limits = state.storage_limits;
        tokio::task::spawn_blocking(move || {
            rg_core::ci::workspaces::refuse_too_large(&repo_path, &commit_sha, &limits)?;
            rg_git::whole_tree::WholeTree::of(&repo_path)
        })
        .await
    };
    let whole = match measured {
        Ok(Ok(whole)) => whole,
        Ok(Err(error)) => return AppError::from(error).into_response(),
        Err(error) => return AppError::internal(format!("{error}")).into_response(),
    };

    // Stream `git archive` stdout straight to the runner with an idle guard
    // instead of buffering the whole tar in memory (card_93d08fc4a67f). A large
    // repo's archive no longer sits in RAM, and a slow-drip runner that stops
    // reading is torn down at ~the idle window (killing git) rather than pinning
    // the buffer + connection until the kernel resets the socket.
    let gateway = match rg_git::cli_gateway::global_gateway().as_ref() {
        Ok(gateway) => gateway,
        Err(error) => return AppError::internal(format!("{error}")).into_response(),
    };
    // The tree and not the commit: the job gets the files as they are committed,
    // as from a checkout. For a commit, git fills in what is marked
    // `export-subst`, and holds each such file in memory (card_74f1177fd892).
    // What is marked `export-ignore` is in it (card_34b64025151b).
    let tree = format!("{commit_sha}^{{tree}}");
    let child = match gateway
        .spawn_async(&["archive", "--format=tar", &tree], Some(whole.path()))
        .await
    {
        Ok(child) => child,
        Err(error) => return AppError::internal(format!("{error}")).into_response(),
    };
    let stream = match crate::http_stream::split_git_child(child) {
        Ok(stream) => crate::http_stream::GitChildStream {
            whole_tree: Some(whole),
            directory: Some(directory),
            ..stream
        },
        Err(error) => return AppError::internal(format!("{error}")).into_response(),
    };
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/x-tar")],
        crate::http_stream::git_child_body_with_idle(
            stream,
            state.http_idle_timeout_secs,
            crate::http_stream::GitStreamSource {
                job_id: Some(job_id),
                repo_path,
                what: "workspace tar",
            },
        ),
    )
        .into_response()
}

/// Download the CI cache archive stored under the `x-cache-key` of an assigned job.
#[utoipa::path(
    get,
    path = "/runners/{id}/jobs/{job_id}/cache",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt returned by poll"),
        ("x-cache-key" = String, Header, description = "Cache key, 1-512 bytes"),
    ),
    responses(
        (status = 200, description = "Cache archive", content_type = "application/x-tar"),
        (status = 206, description = "The part of the archive that `Range` asked for", content_type = "application/x-tar"),
        (status = 416, description = "`Range` begins after the end of the archive"),
        (status = 400, description = "Missing or malformed x-cache-key header", body = serde_json::Value),
        (status = 409, description = "Job is no longer active", body = serde_json::Value),
        (status = 404, description = "Job has no cache configuration, or no cache entry for this key", body = serde_json::Value),
    ),
)]
pub async fn download_cache(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    asked: Asked,
) -> impl IntoResponse {
    let (job, repo_id, pipeline_id) =
        match assigned_job_repo(&state, runner_id, job_id, &headers).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        };
    if !has_a_cache(&job) {
        return AppError::not_found("job has no cache configuration").into_response();
    }
    let key = match cache_key_header(&headers) {
        Ok(key) => key,
        Err(error) => return error.into_response(),
    };
    // This ref's entry, then the default branch's — never another branch's
    // (card_b7a25458b98b).
    let scope = match job_cache_scope(&state, pipeline_id).await {
        Ok(scope) => scope,
        Err(error) => return error.into_response(),
    };
    let mut expired_seen = false;
    let mut live = None;
    let hashes = match cache_version_for_job(&job, &key, None, false) {
        Ok(Some(version)) => scope.restore_versioned_hashes(&version, &key),
        Ok(None) => scope.restore_hashes(&key),
        Err(error) => return error.into_response(),
    };
    for key_hash in hashes {
        // The row is the handle on the archive, not a hint about it: every
        // publication is written under its own name, so a file this lookup
        // cannot reach is residue rather than a cache.
        let entry = match cache_entry_for_download(&state.db, repo_id, &key_hash).await {
            Ok(Some(entry)) => entry,
            Ok(None) => continue,
            Err(error) => return error.into_response(),
        };
        let path = match rg_core::ci_cache::recorded_archive(
            &state.repo_root,
            repo_id,
            &entry.file_path,
        ) {
            Some(path) => path,
            None => {
                return AppError::internal(anyhow::anyhow!(
                    "CI cache entry {} names no archive file",
                    entry.id
                ))
                .into_response()
            }
        };
        if entry.expires_at <= chrono::Utc::now() {
            evict_expired_cache_entry(&state, repo_id, &entry, &path).await;
            expired_seen = true;
            continue;
        }
        if rg_core::ci_cache::holds_nothing(&entry) {
            continue;
        }
        let file = StoredFile {
            path: path.clone(),
            sha256: entry.sha256.clone(),
            packing: Packing::None,
            what: format!("CI cache entry {}", entry.id),
        };
        let response = match state
            .checked_files
            .send(file, &asked, state.http_idle_timeout_secs)
            .await
        {
            Ok(response) => response,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => {
                return cache_path_error("CI cache archive", &path, &error).into_response();
            }
        };
        // Kept for longer also when the archive turns out to be damaged on its way:
        // a job that ends well publishes a new one in its place.
        live = Some((entry, response));
        break;
    }
    let Some((entry, mut response)) = live else {
        return if expired_seen {
            AppError::not_found("cache entry expired").into_response()
        } else {
            AppError::not_found("cache entry not found").into_response()
        };
    };
    let policy = match rg_db::ops::ci_retention_ops::get_policy(&state.db, repo_id).await {
        Ok(policy) => policy,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Err(error) = rg_db::ops::ci_retention_ops::refresh_cache_entry(
        &state.db,
        &entry,
        policy.cache_retention_days,
    )
    .await
    {
        return AppError::from(error).into_response();
    }
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/x-tar"),
    );
    response
}

/// Request body for protocol-12 versioned cache restore/lookup with `restore-keys`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CacheRestoreRequest {
    /// Primary cache key (1-512 UTF-8 bytes, no commas or control characters).
    pub key: String,
    /// Ordered fallback key prefixes to search when `key` misses (up to 16).
    #[serde(default)]
    pub restore_keys: Vec<String>,
    /// 64-character lowercase hex SHA-256 of the normalized cache `paths` list.
    pub version: String,
    /// When true, return hit metadata headers with an empty body without
    /// streaming the archive.
    #[serde(default)]
    pub lookup_only: bool,
}

fn validate_cache_version_hex(version: &str) -> Result<(), AppError> {
    if version.len() != 64
        || !version
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(AppError::bad_request(
            "cache version must be a 64-character lowercase hex SHA-256 digest",
        ));
    }
    Ok(())
}

/// Look up and (unless `lookup_only`) stream a protocol-12 versioned CI cache
/// archive matching `key` (exact) or the first matching prefix in `restore_keys`.
#[utoipa::path(
    post,
    path = "/runners/{id}/jobs/{job_id}/cache/restore",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
        ("x-plombir-git-job-attempt" = i64, Header, description = "The attempt returned by poll"),
    ),
    request_body = CacheRestoreRequest,
    responses(
        (status = 200, description = "Cache archive (or empty body when lookup_only=true), with x-plombir-git-cache-hit and x-plombir-git-cache-matched-key headers", content_type = "application/x-tar"),
        (status = 400, description = "Missing attempt, invalid cache inputs or undeclared path version", body = serde_json::Value),
        (status = 409, description = "Job is no longer active", body = serde_json::Value),
        (status = 404, description = "Job has no cache configuration, or no matching cache entry found", body = serde_json::Value),
    ),
)]
pub async fn restore_cache_versioned(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    asked: Asked,
    headers: HeaderMap,
    Json(body): Json<CacheRestoreRequest>,
) -> impl IntoResponse {
    let (job, repo_id, pipeline_id) =
        match assigned_job_repo(&state, runner_id, job_id, &headers).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        };
    if let Err(error) = require_attempt_header(&headers) {
        return error.into_response();
    }
    if !has_a_cache(&job) {
        return AppError::not_found("job has no cache configuration").into_response();
    }
    if let Err(why) = rg_core::ci::check_actions_cache_key(&body.key) {
        return AppError::bad_request(why).into_response();
    }
    if let Err(why) = rg_core::ci::check_actions_cache_restore_keys(&body.restore_keys) {
        return AppError::bad_request(why).into_response();
    }
    if let Err(error) = validate_cache_version_hex(&body.version) {
        return error.into_response();
    }
    if let Err(error) = cache_version_for_job(&job, &body.key, Some(&body.version), false) {
        return error.into_response();
    }
    let scope = match job_cache_scope(&state, pipeline_id).await {
        Ok(scope) => scope,
        Err(error) => return error.into_response(),
    };
    let found = match rg_core::ci_cache::find_versioned_cache_entry(
        &state.repo_root,
        &state.db,
        repo_id,
        &scope,
        &body.version,
        &body.key,
        &body.restore_keys,
    )
    .await
    {
        Ok(Some(found)) => found,
        Ok(None) => return AppError::not_found("cache entry not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    let entry = found.entry;
    let path =
        match rg_core::ci_cache::recorded_archive(&state.repo_root, repo_id, &entry.file_path) {
            Some(path) => path,
            None => {
                return AppError::internal(anyhow::anyhow!(
                    "CI cache entry {} names no archive file",
                    entry.id
                ))
                .into_response();
            }
        };
    let hit_header = if found.exact { "exact" } else { "prefix" };
    let matched_encoded = urlencoding::encode(&found.matched_key);
    let matched_header = match axum::http::HeaderValue::from_str(&matched_encoded) {
        Ok(value) => value,
        Err(error) => {
            return AppError::internal(anyhow::anyhow!("encode matched cache key header: {error}"))
                .into_response();
        }
    };

    let mut response = if body.lookup_only {
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return AppError::not_found("cache entry not found").into_response();
        }
        (StatusCode::OK, Body::empty()).into_response()
    } else {
        let file = StoredFile {
            path: path.clone(),
            sha256: entry.sha256.clone(),
            packing: Packing::None,
            what: format!("CI cache entry {}", entry.id),
        };
        match state
            .checked_files
            .send(file, &asked, state.http_idle_timeout_secs)
            .await
        {
            Ok(response) => response,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return AppError::not_found("cache entry not found").into_response();
            }
            Err(error) => {
                return cache_path_error("CI cache archive", &path, &error).into_response();
            }
        }
    };

    let policy = match rg_db::ops::ci_retention_ops::get_policy(&state.db, repo_id).await {
        Ok(policy) => policy,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Err(error) = rg_db::ops::ci_retention_ops::refresh_cache_entry(
        &state.db,
        &entry,
        policy.cache_retention_days,
    )
    .await
    {
        return AppError::from(error).into_response();
    }

    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/x-tar"),
    );
    headers.insert(
        axum::http::HeaderName::from_static("x-plombir-git-cache-hit"),
        axum::http::HeaderValue::from_static(hit_header),
    );
    headers.insert(
        axum::http::HeaderName::from_static("x-plombir-git-cache-matched-key"),
        matched_header,
    );
    response
}

/// Retire an expired cache row and its archive.
///
/// Deletes the observed expired row first. If a concurrent upload or restore
/// refreshed/replaced it, the conditional delete returns false and its archive
/// must stay exactly where the now-live row expects it.
async fn evict_expired_cache_entry(
    state: &AppState,
    repo_id: i64,
    entry: &rg_db::entities::ci_cache_entry::Model,
    path: &std::path::Path,
) {
    match rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(&state.db, entry).await {
        Ok(true) => match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            // Already gone: eviction had nothing to do, not a failure.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                repo_id,
                cache_entry_id = entry.id,
                path = %path.display(),
                error = %error,
                "expired CI cache row is gone, but its archive could not be deleted"
            ),
        },
        Ok(false) => {}
        Err(error) => tracing::warn!(
            repo_id,
            cache_entry_id = entry.id,
            error = %format!("{error:#}"),
            "expired CI cache entry kept because its conditional delete failed"
        ),
    }
}

/// One CI cache archive that has been received in full but is not yet the
/// publication any row names.
#[derive(Debug)]
struct StagedCacheArchive {
    path: tempfile::TempPath,
    len: u64,
    sha256: String,
}

/// Stream one cache archive into a request-private spool beside where it will
/// live, digesting it as it goes.
///
/// The route takes a gigabyte by default, and before this the handler took the body as
/// `Bytes`: the declared ceiling was also the amount of heap one request could
/// hold, so N runners publishing at once cost N gigabytes of this process.
/// Spooling makes the ceiling a disk number rather than a memory number, and the
/// digest is folded into the same pass so the archive is never read twice.
///
/// The spool is created in `directory` rather than under a `.tmp` sibling so the
/// rename that publishes it is a same-directory one, which cannot fail across
/// devices — and until that rename the `TempPath` retires the partial file on
/// every path out of the handler, including the refusals below.
///
/// Over-ceiling bodies answer `413`: `max_bytes` is the handler's own backstop
/// for a chunked upload that never declared a `Content-Length`, and the
/// transport layer's `LengthLimitError` — which surfaces here as a body error
/// rather than as a rejection — is mapped to the same status instead of being
/// reported as a malformed request.
async fn stage_cache_archive(
    body: Body,
    directory: &std::path::Path,
    max_bytes: usize,
) -> Result<StagedCacheArchive, AppError> {
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let staged = rg_core::ci_cache::spool_in(directory)
        .map_err(|error| cache_path_error("CI cache staging file", directory, &error))?;
    let (file, path) = staged.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut len = 0_usize;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let inner = error.into_inner();
                if crate::body_limit::is_length_limit_error(&*inner) {
                    return Err(AppError::payload_too_large(format!(
                        "cache archive exceeds the configured {max_bytes}-byte request limit"
                    )));
                }
                return Err(AppError::bad_request(format!(
                    "failed to read cache archive body: {inner}"
                )));
            }
        };
        len = len
            .checked_add(chunk.len())
            .filter(|size| *size <= max_bytes)
            .ok_or_else(|| {
                AppError::payload_too_large(format!(
                    "cache archive exceeds the configured {max_bytes}-byte request limit"
                ))
            })?;
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|error| cache_path_error("CI cache staging file", &path, &error))?;
    }
    file.flush()
        .await
        .map_err(|error| cache_path_error("CI cache staging file", &path, &error))?;
    drop(file);

    Ok(StagedCacheArchive {
        path,
        len: len as u64,
        sha256: hex::encode(hasher.finalize()),
    })
}

/// Store a CI cache archive under the `x-cache-key` of an assigned job.
#[utoipa::path(
    put,
    path = "/runners/{id}/jobs/{job_id}/cache",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID, which must be assigned to this runner"),
        ("x-cache-key" = String, Header, description = "Cache key, 1-512 bytes"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    request_body(
        content = String,
        description = "Cache archive, not empty and not over `[ci].archive_max_mb`",
        content_type = "application/x-tar",
    ),
    responses(
        (status = 204, description = "Cache entry stored"),
        (status = 400, description = "Job has no cache configuration, bad x-cache-key, or empty archive", body = serde_json::Value),
        (status = 404, description = "Job, stage or pipeline not found", body = serde_json::Value),
        (status = 409, description = "The job is no longer active (canceled or settled); nothing was stored", body = serde_json::Value),
        (status = 413, description = "Cache archive exceeds `[ci].archive_max_mb`, or a `[limits]` ceiling of the repository has no room for it", body = serde_json::Value),
    ),
)]
pub async fn upload_cache(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    body: Body,
) -> impl IntoResponse {
    let (job, repo_id, pipeline_id) =
        match assigned_job_repo(&state, runner_id, job_id, &headers).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        };
    // The next run restores what this one stores, so a canceled run must not
    // be the one that stores it.
    if !has_a_cache(&job) {
        return AppError::bad_request("job has no cache configuration").into_response();
    }
    let key = match cache_key_header(&headers) {
        Ok(key) => key,
        Err(error) => return error.into_response(),
    };
    let version = match headers.get("x-plombir-git-cache-version") {
        Some(value) => match value.to_str() {
            Ok(version) => {
                if let Err(error) = validate_cache_version_hex(version) {
                    return error.into_response();
                }
                if let Err(why) = rg_core::ci::check_actions_cache_key(&key) {
                    return AppError::bad_request(why).into_response();
                }
                Some(version.to_owned())
            }
            Err(_) => {
                return AppError::bad_request("invalid x-plombir-git-cache-version header")
                    .into_response();
            }
        },
        None => None,
    };
    // Only ever this ref's entry: a branch must not write the entry the
    // default branch restores (card_b7a25458b98b).
    let scope = match job_cache_scope(&state, pipeline_id).await {
        Ok(scope) => scope,
        Err(error) => return error.into_response(),
    };
    let version = match cache_version_for_job(&job, &key, version.as_deref(), true) {
        Ok(version) => version,
        Err(error) => return error.into_response(),
    };
    let key_hash = match version.as_deref() {
        Some(version) => scope.save_versioned_hash(version, &key),
        None => scope.save_hash(&key),
    };
    let own_scope_hash = scope.own_scope_hash();
    let directory = rg_core::ci_cache::archive_dir(&state.repo_root, repo_id);
    if let Err(error) = tokio::fs::create_dir_all(&directory).await {
        return cache_path_error("CI cache directory", &directory, &error).into_response();
    }
    // Spool the archive to disk as it arrives, digesting it on the way. The
    // request may be a gigabyte and more; the ceiling bounds what a job may store, and
    // this is what keeps that number off the heap — an over-ceiling body is
    // refused mid-stream rather than after all of it has been collected, and
    // the spool retires itself on every path that does not persist it.
    let staged = match stage_cache_archive(body, &directory, archive_max_bytes(&state)).await {
        Ok(staged) => staged,
        Err(error) => return error.into_response(),
    };
    let StagedCacheArchive {
        path: spool,
        len,
        sha256,
    } = staged;
    if len == 0 {
        return AppError::bad_request("cache archive must contain at least 1 byte").into_response();
    }
    // A gigabyte takes its time. The job may have been canceled since, or handed
    // back and started again.
    if let Err(error) = assigned_active_job(&state, runner_id, job_id, &headers).await {
        return error.into_response();
    }
    let size = len as i64;
    // From a runner that does not look itself. It has done what it could, and an
    // entry the key has already is worth more.
    if rg_core::ci_cache::is_empty_archive(size) {
        tracing::debug!(
            runner_id,
            job_id,
            "a cache with nothing in it was not stored"
        );
        return StatusCode::NO_CONTENT.into_response();
    }
    let meta = version
        .as_deref()
        .map(|version_hash| rg_db::ops::ci_retention_ops::CacheKeyMeta {
            scope_hash: &own_scope_hash,
            version_hash,
            cache_key: &key,
        });
    match rg_core::ci_cache::publish_cache_for_job(
        &state.db,
        &state.repo_root,
        repo_id,
        &key_hash,
        spool,
        size,
        &sha256,
        &state.storage_limits,
        meta,
        Some((job.id, job.attempt)),
    )
    .await
    {
        Ok((_, true)) => StatusCode::NO_CONTENT.into_response(),
        Ok((_, false)) => (
            StatusCode::NO_CONTENT,
            [("x-plombir-git-cache-present", "1")],
        )
            .into_response(),
        Err(error) if error.is::<rg_db::ops::ci_retention_ops::StaleCacheAttempt>() => {
            StatusCode::CONFLICT.into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

/// The job named by `{job_id}`, provided it is the one this runner was given.
///
/// `{job_id}` is an instance-wide primary key, so "somebody else's job" and "no
/// such job" have to be indistinguishable from the outside: answering `403` to
/// one and `404` to the other turns the pair into an existence oracle over every
/// pipeline on the instance, private repositories included, and a runner needs
/// nothing but a `for` loop to read it. A runner token is handed out by an
/// instance admin, so the perimeter is a trusted runner rather than any account
/// — which is why this was `low` and not why it was fine.
///
/// The rule is the project's, not this module's: `api::boards` states it as
/// "a mismatch answers 404, not 403: a 403 would confirm the id exists", and
/// the user- and repository-scoped axes already follow it. This is the runner
/// axis, in one function rather than the six copies it replaces — the copies
/// are how a rule ends up applied five times out of six.
///
/// The lookup's own failure stays a failure: `AppError::from` classifies a dead
/// pool as a retryable `503`, so a check that could not run is never reported
/// as a check that said no.
///
/// Every request about a job comes through here, and is a word about it
/// ([`keep_alive`]). Here and in what is built on it the job comes without its log:
/// `log` is `None`, whatever the row has.
pub(crate) async fn assigned_job(
    state: &AppState,
    runner_id: i64,
    job_id: i64,
) -> Result<rg_db::entities::pipeline_job::Model, AppError> {
    let job = crate::metrics::time_db(
        "pipeline.get_job",
        rg_db::ops::pipeline_ops::get_job_without_log(&state.db, job_id),
    )
    .await
    .map_err(|error| {
        tracing::error!(runner_id, job_id, error = %format!("{error:#}"), "assigned_job: get_job failed");
        AppError::from(error)
    })?;
    match job {
        Some(job) if job.runner_id == Some(runner_id) => {
            keep_alive(state, runner_id, &job).await;
            Ok(job)
        }
        _ => Err(AppError::not_found("job not found")),
    }
}

/// Writes down that a running job was heard of, once its own last word is older
/// than [`OPPORTUNISTIC_REFRESH_WINDOW`].
///
/// [`authenticate_runner`] does so only when the *runner* has been silent that
/// long. Two processes with one registration keep each other from it: the poll
/// and the heartbeat of one make the runner fresh and say nothing about the job
/// of the other, which would be ended as lost while it runs.
async fn keep_alive(state: &AppState, runner_id: i64, job: &rg_db::entities::pipeline_job::Model) {
    let heard = job
        .updated_at
        .is_some_and(|at| !refresh_due(at.and_utc(), chrono::Utc::now()));
    if job.status != "running" || heard {
        return;
    }
    let held = [(job.id, Some(job.attempt))];
    if let Err(error) =
        rg_db::ops::pipeline_ops::touch_held_jobs(&state.db_write, runner_id, &held).await
    {
        tracing::warn!(runner_id, job_id = job.id, error = %format!("{error:#}"), "could not record that a job was heard of");
    }
}

/// [`assigned_job`], for a call that *publishes* something on the job's behalf.
///
/// A cache entry or an artifact outlives the job that made it: the next run
/// restores the cache, and whoever downloads `bundle` gets the artifact. A job
/// that was canceled while it ran must not ship either — a canceled deploy's
/// build is exactly the output nobody asked for (card_a0377b61860e). The
/// runner is told `409`, the same answer `start` gives a job that settled
/// before it began, and a runner older than the job-status route is held to it
/// here whether or not it asks first.
///
/// The attempt is part of it, as in [`reported_job`]. An upload asks twice:
/// before its body is read, and again before what it brought is kept.
pub(crate) async fn assigned_active_job(
    state: &AppState,
    runner_id: i64,
    job_id: i64,
    headers: &HeaderMap,
) -> Result<rg_db::entities::pipeline_job::Model, AppError> {
    let job = reported_job(state, runner_id, job_id, headers).await?;
    refuse_settled_job(runner_id, &job)?;
    Ok(job)
}

/// Require `x-plombir-git-job-attempt` to be present and valid on protocol-11
/// routes that do not need pre-protocol-9 compatibility.
pub(crate) fn require_attempt_header(headers: &HeaderMap) -> Result<i64, AppError> {
    attempt_header(headers)?.ok_or_else(|| {
        AppError::bad_request(format!(
            "missing {} header",
            rg_core::ci::JOB_ATTEMPT_HEADER
        ))
    })
}

/// [`assigned_job`] at the attempt the report is for. The request was let in on
/// that attempt already, but its body may have been a long time coming.
async fn reported_job(
    state: &AppState,
    runner_id: i64,
    job_id: i64,
    headers: &HeaderMap,
) -> Result<rg_db::entities::pipeline_job::Model, AppError> {
    let job = assigned_job(state, runner_id, job_id).await?;
    match attempt_header(headers)? {
        Some(attempt) if attempt != job.attempt => Err(AppError::not_found("job not found")),
        _ => Ok(job),
    }
}

/// The half of [`assigned_active_job`] for a handler that already holds the job.
fn refuse_settled_job(
    runner_id: i64,
    job: &rg_db::entities::pipeline_job::Model,
) -> Result<(), AppError> {
    if rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
        return Ok(());
    }
    tracing::info!(
        runner_id,
        job_id = job.id,
        status = %job.status,
        "refused to publish output for a job that is no longer active"
    );
    Err(AppError::conflict("job is no longer active"))
}

async fn assigned_job_repo(
    state: &AppState,
    runner_id: i64,
    job_id: i64,
    headers: &HeaderMap,
) -> Result<(rg_db::entities::pipeline_job::Model, i64, i64), AppError> {
    let job = assigned_active_job(state, runner_id, job_id, headers).await?;
    let stage = rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::not_found("pipeline stage not found"))?;
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::not_found("pipeline not found"))?;
    Ok((job, pipeline.repo_id, pipeline.id))
}

/// The cache scope of the job's pipeline — see [`rg_core::ci_cache::CacheScope`].
async fn job_cache_scope(
    state: &AppState,
    pipeline_id: i64,
) -> Result<rg_core::ci_cache::CacheScope, AppError> {
    rg_core::ci_cache::scope_of_pipeline(&state.db, pipeline_id)
        .await
        .map_err(AppError::from)
}

/// Read the metadata that makes a cache archive safe to serve.
///
/// A lookup error is not a cache miss: without this row we cannot enforce the
/// expiry or compare the archive against its recorded content digest.
async fn cache_entry_for_download(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    key_hash: &str,
) -> Result<Option<rg_db::entities::ci_cache_entry::Model>, AppError> {
    rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, key_hash)
        .await
        .map_err(AppError::from)
}

fn cache_key_header(headers: &HeaderMap) -> Result<std::borrow::Cow<'_, str>, AppError> {
    let raw = headers
        .get("x-cache-key")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| AppError::bad_request("missing x-cache-key header"))?;
    let encoded = headers
        .get("x-plombir-git-cache-key-encoded")
        .and_then(|value| value.to_str().ok())
        == Some("1");
    let key = if encoded {
        if raw.is_empty() || raw.len() > 512 * 3 {
            return Err(AppError::bad_request("cache key must contain 1-512 bytes"));
        }
        urlencoding::decode(raw)
            .map_err(|_| AppError::bad_request("invalid percent-encoded x-cache-key"))?
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    if key.is_empty() || key.len() > 512 {
        return Err(AppError::bad_request("cache key must contain 1-512 bytes"));
    }
    Ok(key)
}

/// One actionable error for a filesystem failure on the server side of the CI
/// cache.
///
/// The archive path is `_ci_cache/<repo_id>/<sha256-of-cache-key>.<publication>.tar`
/// under `repo_root`: it is built inside the handler and never appears in the
/// request, so a bare `io::Error` hands the operator an errno for a file they
/// cannot locate. This is the same directory the runner reports through
/// `rg_ci`'s cache diagnostics — both halves quote one remedy, because one
/// mis-owned bind-mount is what breaks both.
fn cache_path_error(what: &str, path: &std::path::Path, error: &std::io::Error) -> AppError {
    AppError::internal(rg_core::platform::fs::describe_path_error(
        what,
        path,
        error,
        rg_core::platform::fs::CI_CACHE_DIR_HINT,
    ))
}

/// Hex-encoded SHA-256 of a cache archive's *contents* (distinct from the
/// scoped key hash of [`rg_core::ci_cache::CacheScope`]). Used to record and later
/// verify the integrity of the stored archive.
///
/// Kept for tests that spot-check the digest recorded by
/// [`stage_cache_archive`]. The download path never hashes the whole archive
/// as one buffer: `crate::stored_file` checks it as it goes out.
#[cfg(test)]
fn cache_content_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// The secrets one job is handed: the repository-wide scope, plus its
/// environment's own when it declares one, one value per name.
async fn decrypted_repo_secrets(
    state: &AppState,
    repo_id: i64,
    environment_id: Option<i64>,
) -> anyhow::Result<Vec<(String, String)>> {
    let key = rg_core::auth::encryption::derive_key(&state.encryption_key);
    let mut values = Vec::new();
    for secret in
        rg_db::ops::ci_secret_ops::list_for_job(&state.db, repo_id, environment_id).await?
    {
        values.push((
            secret.name,
            rg_core::auth::encryption::decrypt(&secret.encrypted_value, &key)?,
        ));
    }
    Ok(values)
}

fn encrypt_job_mask(state: &AppState, secrets: &[String]) -> anyhow::Result<String> {
    rg_core::agent::job::seal_mask_snapshot(secrets, &state.encryption_key)
}

fn decrypt_job_mask(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
) -> anyhow::Result<Vec<String>> {
    let snapshot = job
        .mask_secrets_encrypted
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("job has no issued secret snapshot"))?;
    rg_core::agent::job::open_mask_snapshot(snapshot, &state.encryption_key)
}

/// Every secret value of the job's repository, in every scope, for masking
/// its log.
///
/// Wider than what the job was handed on purpose: masking a value the job
/// never saw costs nothing, while scoping the mask the way delivery is scoped
/// would let a value through the day those two rules drift apart.
async fn secrets_for_job(state: &AppState, stage_id: i64) -> anyhow::Result<Vec<String>> {
    let stage = rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, stage_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("pipeline stage not found"))?;
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("pipeline not found"))?;
    let key = rg_core::auth::encryption::derive_key(&state.encryption_key);
    rg_db::ops::ci_secret_ops::list_by_repo(&state.db, pipeline.repo_id)
        .await?
        .into_iter()
        .map(|secret| rg_core::auth::encryption::decrypt(&secret.encrypted_value, &key))
        .collect()
}

/// POST /api/v1/runners/:id/jobs/:job_id/finish
/// Notify server that the runner has finished executing a job.
#[utoipa::path(
    post,
    path = "/runners/{id}/jobs/{job_id}/finish",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "Runner ID"),
        ("job_id" = i64, Path, description = "Job ID"),
        ("x-plombir-git-job-attempt" = Option<i64>, Header, description = "The attempt the poll handed out (runner protocol 9); another one answers 404"),
    ),
    request_body(content = FinishJobRequest, description = "Job completion status"),
    responses(
        (status = 200, description = "Job finished", body = serde_json::Value),
        (status = 404, description = "Job not found", body = serde_json::Value),
        (status = 409, description = "The job already ended otherwise: canceled, or lost by its runner", body = serde_json::Value),
    ),
)]
pub async fn finish_job(
    State(state): State<AppState>,
    Path((runner_id, job_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    request: Request,
) -> impl IntoResponse {
    let read = body_room::read_report::<Json<FinishJobRequest>>(request).await;
    let (Json(req), _room) = match read {
        Ok(read) => read,
        Err(answer) => return answer,
    };
    // Ahead of the lookup: a status this server cannot classify must not reach
    // the column at all. Stored verbatim it settled the job while every roll-up
    // read it as unfinished, so the stage and the pipeline stayed `running` for
    // good and the PR's required checks never unblocked — all behind a
    // `200 OK` (card_39bf6a755499).
    let mut reported = match rg_core::ci::JobStatus::parse_runner_report(&req.status) {
        Ok(status) => status,
        Err(error) => return AppError::from(error).into_response(),
    };
    let mut exit_code = req.exit_code;
    // What the log says of what the job left and is not kept.
    let mut notices = Vec::new();

    let job = match reported_job(&state, runner_id, job_id, &headers).await {
        Ok(job) => job,
        Err(error) => return error.into_response(),
    };

    // What a job leaves for the jobs that need it, however it ended — recorded
    // while it is still active, so it is in place before the roll-up below can
    // release the next stage. Once the attempt has already settled (canceled,
    // lost, or completed on an earlier call whose answer the runner never saw),
    // its mask snapshot is already cleared and its outputs are ignored here —
    // the report still goes to `finish_runner_job` for stop confirmation,
    // runner release, and idempotent replay or 409 conflict.
    if !req.outputs.is_empty() && rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
        // The address of the environment travels with them and is none of them.
        let outputs = req.outputs.iter();
        let size = outputs
            .filter(|(name, _)| *name != rg_core::ci::ENVIRONMENT_URL)
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>();
        // The runner already holds a job to GitHub's 1 MiB.
        let limit = rg_core::ci::MAX_JOB_OUTPUT_BYTES;
        if size > limit {
            return AppError::bad_request(format!(
                "the job's outputs take {size} bytes, more than the {limit} a job may leave"
            ))
            .into_response();
        }
        // Made once: a mask of many secrets is large, and so may the outputs be many.
        let mask = match RunnerLogMask::of(&state, &job).await {
            Ok(mask) => mask,
            Err(response) => return response,
        };
        let mut masked: std::collections::BTreeMap<_, _> = req
            .outputs
            .iter()
            .map(|(name, value)| (name.clone(), mask.mask(value)))
            .collect();
        let deployed_to = rg_core::ci::environment_url::take(&mut masked);
        notices.extend(deployed_to.notice);
        if let Some(url) = &deployed_to.address {
            let recorded = rg_db::ops::pipeline_step_ops::record_runner_job_environment_url(
                &state.db, &job, url,
            );
            if let Err(error) = recorded.await {
                return AppError::from(error).into_response();
            }
        }
        if !masked.is_empty() {
            let json = match serde_json::to_string(&masked) {
                Ok(json) => json,
                Err(error) => return AppError::internal(error.to_string()).into_response(),
            };
            let left = json.len();
            let not_kept =
                match rg_db::ops::pipeline_step_ops::run_outputs_refusal(&state.db, &job, left)
                    .await
                {
                    Ok(reason) => reason,
                    Err(error) => return AppError::from(error).into_response(),
                };
            if let Some(reason) = not_kept {
                notices.push(reason);
                // As a job whose own outputs pass the limit of a job.
                if exit_code == 0 {
                    exit_code = -1;
                }
                reported = rg_core::ci::JobStatus::Failed;
            } else if let Err(error) =
                rg_db::ops::pipeline_step_ops::record_runner_job_outputs(&state.db, &job, &json)
                    .await
            {
                return AppError::from(error).into_response();
            }
        }
    }

    // The mandatory state transition is one transaction: job outcome, runner
    // availability and any stage/pipeline roll-up either all commit or all
    // remain retryable. The operation preserves the conditional-write fencing
    // against a cancellation that settled the job while it was executing.
    let transition = match rg_db::ops::pipeline_ops::finish_runner_job(
        &state.db,
        runner_id,
        &job,
        reported.as_str(),
        Some(exit_code),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    {
        Ok(transition) => transition,
        Err(error) => {
            tracing::error!(
                runner_id,
                job_id,
                error = %format!("{error:#}"),
                "finish_job: atomic graph transition failed"
            );
            return AppError::from(error).into_response();
        }
    };

    if !transition.job_settled {
        tracing::info!(
            runner_id,
            job_id,
            reported = %req.status,
            "finish_job: late completion for a job that already settled — not applied"
        );
        return AppError::conflict(
            "job already settled (canceled or completed) — completion not applied",
        )
        .into_response();
    }

    if !notices.is_empty() && transition.job_completed_now {
        let line = format!("\n{}\n", notices.join("\n"));
        match state.log_write_queue.write(job.id, &line).await {
            Ok(()) => crate::ws::push_job_log(&state.notification_hub, job.id, &line).await,
            Err(error) => tracing::warn!(
                job_id,
                error = %format!("{error:#}"),
                "failed to say in a job's log what of it was not kept"
            ),
        }
    }
    // A runner that repeats its report gets the same answer and changes nothing.
    if transition.job_completed_now {
        name_what_was_done_otherwise(&state, &job, runner_protocol(&headers)).await;
    }
    after_job_settled(&state, &job, reported.as_str(), transition).await;

    (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response()
}

/// Put what [`StoredJobContext::done_otherwise_by`] says into the log of a job
/// that ended without it: [`upload_log`] adds it to the whole log, which a
/// runner gives up on when the server does not take it, and ends the job.
async fn name_what_was_done_otherwise(
    state: &AppState,
    job: &rg_db::entities::pipeline_job::Model,
    protocol: u32,
) {
    let context: StoredJobContext = stored(job.job_context.as_deref());
    let Some(notice) =
        context.done_otherwise_by(protocol, job.steps.as_deref(), job.artifacts.is_some())
    else {
        return;
    };
    // The whole log ends with it, and may have come since `job` was read.
    let length = i64::try_from(notice.chars().count()).unwrap_or(i64::MAX);
    let read = |from| rg_db::ops::pipeline_ops::get_job_log_slice(&state.db, job.id, from, length);
    let end = match read(0).await {
        Ok(Some(log)) => read((log.total_length.unwrap_or_default() - length).max(0)).await,
        other => other,
    };
    let result = match end {
        Ok(Some(slice)) if slice.content.as_deref() == Some(notice.as_str()) => return,
        Ok(_) => state
            .log_write_queue
            .write(job.id, &notice)
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => crate::ws::push_job_log(&state.notification_hub, job.id, &notice).await,
        Err(error) => tracing::warn!(
            job_id = job.id,
            error = %format!("{error:#}"),
            "failed to say in a job's log what its older runner did otherwise"
        ),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct FinishJobRequest {
    /// Parsed by [`rg_core::ci::JobStatus::parse_runner_report`] — the domain
    /// lives in that type, not in a comment here.
    status: String,
    exit_code: i32,
    /// A job of steps' resolved `outputs:`. Masked here before the
    /// jobs that need it can read them.
    #[serde(default)]
    outputs: std::collections::BTreeMap<String, String>,
}

/// GET /api/v1/admin/runners
/// List all runners (admin only).
#[utoipa::path(
    get,
    path = "/admin/runners",
    tag = "Runners",
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_runners_admin(
    State(state): State<AppState>,
    _admin: InstanceAdmin,
) -> impl IntoResponse {
    match rg_db::ops::runner_ops::list_all(&state.db).await {
        Ok(runners) => {
            let mut resp = Vec::with_capacity(runners.len());
            for runner in runners {
                match runner_info_response(&state, runner).await {
                    Ok(response) => resp.push(response),
                    Err(error) => return error.into_response(),
                }
            }
            (StatusCode::OK, Json(resp)).into_response()
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "list_runners_admin failed");
            AppError::from(e).into_response()
        }
    }
}

/// One runner of a repository, as its administrators see it — GitHub's
/// `GET /repos/{owner}/{repo}/actions/runners` shape plus when it last spoke.
#[derive(Serialize, ToSchema)]
pub struct RepoRunnerResponse {
    id: i64,
    name: String,
    /// `online` while the runner polls or runs a job, `offline` once it
    /// stopped or the watchdog stopped hearing from it.
    status: &'static str,
    /// Whether the runner is executing a job right now.
    busy: bool,
    labels: Vec<String>,
    /// The last time the runner authenticated to the server.
    last_seen_at: String,
    version: Option<String>,
    os: Option<String>,
    arch: Option<String>,
}

/// GET /api/v1/repos/{owner}/{name}/actions/runners
///
/// The runners registered for this repository, for its administrators.
///
/// Until this existed the only reader was `/admin/runners`, an instance-admin
/// session: a monitor watching one repository's CI had to hold the instance's
/// keys, or settle for "the runner's process is up" — which a runner whose
/// token was revoked, or whose network is gone, also is (card_28cc6b110902).
/// The token hash never leaves the row.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/actions/runners",
    tag = "Runners",
    params(
        ("owner" = String, Path, description = "Repository owner"),
        ("name" = String, Path, description = "Repository name"),
    ),
    responses(
        (status = 200, description = "Success", body = Vec<RepoRunnerResponse>),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Not an administrator of the repository", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
    ),
)]
pub async fn list_repo_runners(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    let runners = match rg_db::ops::runner_ops::list_for_repo(&state.db, repo.id).await {
        Ok(runners) => runners,
        Err(error) => {
            tracing::error!(
                repo_id = repo.id,
                error = %format!("{error:#}"),
                "list_repo_runners failed"
            );
            return AppError::from(error).into_response();
        }
    };
    let mut response = Vec::with_capacity(runners.len());
    for runner in runners {
        // One row whose labels cannot be read must not blind the listing a
        // monitor polls to the liveness of every other runner: the row is
        // listed without them and the operator is told, as the registration
        // audit entry does with the same column.
        let labels = if runner.labels.trim().is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&runner.labels).unwrap_or_else(|error| {
                tracing::warn!(
                    runner_id = runner.id,
                    error = %error,
                    "list_repo_runners: stored runner labels are not a JSON list; listed without them"
                );
                Vec::new()
            })
        };
        response.push(RepoRunnerResponse {
            id: runner.id,
            name: runner.name,
            status: if runner.status == "offline" {
                "offline"
            } else {
                "online"
            },
            busy: runner.status == "busy",
            labels,
            last_seen_at: runner.last_seen_at.to_string(),
            version: runner.version,
            os: runner.os,
            arch: runner.arch,
        });
    }
    (StatusCode::OK, Json(response)).into_response()
}

// ── Runner Token Authentication ──────────────────────────

/// Extract and validate runner Bearer token from Authorization header.
///
/// Used as a route-layer middleware via `from_fn_with_state`.
/// The runner_id is extracted from the path to verify token ownership.
/// Also refreshes the heartbeat — on `/heartbeat` always, elsewhere at most
/// once per [`OPPORTUNISTIC_REFRESH_WINDOW`].
/// What became of the `last_seen_at` refresh `authenticate_runner` performs on
/// every authenticated runner request.
///
/// The refresh is opportunistic for every route but `/heartbeat`: a runner
/// reporting a finished job has done the work whether or not its liveness
/// timestamp could be rewritten, and failing that report would throw away a
/// result the runner cannot reproduce. So the middleware carries the outcome
/// forward in the request extensions rather than deciding for the handler, and
/// only `heartbeat` — where the refresh *is* the request — turns a failure into
/// a failed response.
#[derive(Clone, Copy, Debug)]
pub enum HeartbeatRefresh {
    /// `last_seen_at` was written.
    Persisted,
    /// The write failed against an unreachable database — retryable, so the
    /// runner's next heartbeat may well land (503).
    Unavailable,
    /// The write failed for a reason retrying will not fix (500).
    Failed,
    /// Not attempted: `last_seen_at` was written less than
    /// [`OPPORTUNISTIC_REFRESH_WINDOW`] ago, and this request is not
    /// `/heartbeat`. Never produced for `/heartbeat`.
    Recent,
}

/// How stale `last_seen_at` must be before a runner request other than
/// `/heartbeat` rewrites it.
///
/// A runner polls every few seconds, and each refresh is a write transaction —
/// on SQLite, a turn on the instance's one write lock — so N idle runners used
/// to cost N writes every poll interval for a fact nothing reads at that
/// resolution (card_c6dd2bed5613). Its readers are coarse: a runner goes
/// offline after 90 s without a refresh ([`crate::hearing::RUNNER_SILENCE`]) and a running
/// job is reclaimed after 600 s without one ([`crate::hearing::JOB_SILENCE`]), and the
/// runner's own `/heartbeat` — which always writes — comes every 30 s. Fifteen
/// seconds of staleness moves neither deadline.
const OPPORTUNISTIC_REFRESH_WINDOW: chrono::Duration = chrono::Duration::seconds(15);

/// Whether this request has to rewrite `last_seen_at`: always on
/// `/heartbeat`, whose answer is a statement about that write; otherwise only
/// once the stored value is older than [`OPPORTUNISTIC_REFRESH_WINDOW`]. A
/// value in the future (the clock stepped back) counts as stale, so a skewed
/// row is repaired rather than trusted until the clock catches up.
fn heartbeat_write_due(
    path: &str,
    last_seen_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if path.trim_end_matches('/').ends_with("/heartbeat") {
        return true;
    }
    refresh_due(last_seen_at, now)
}

fn refresh_due(
    last_heard_of: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let age = now - last_heard_of;
    age < chrono::Duration::zero() || age >= OPPORTUNISTIC_REFRESH_WINDOW
}

pub async fn authenticate_runner(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Every refusal below travels as `AppError` — the same `ErrorResponse`
    // envelope every other `/api/v1` handler emits, so a runner client can
    // branch on `error.code` (`BAD_REQUEST`, `UNAUTHORIZED`, `FORBIDDEN`)
    // instead of pattern-matching a free-form string. The `/api/v1`
    // `api_rejection_envelope` layer deliberately leaves `401`/`403` alone
    // (package protocols mounted under the same prefix have their own
    // formats), so this middleware has to produce the envelope itself.
    let runner_id = match extract_runner_id_from_path(request.uri().path()) {
        Some(id) => id,
        None => return AppError::bad_request("missing runner ID in path").into_response(),
    };

    let auth_header = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => {
            return AppError::unauthorized("missing or invalid Authorization header")
                .into_response();
        }
    };

    match rg_db::ops::runner_ops::find_by_token(&state.db, token).await {
        Ok(Some(runner)) if runner.id == runner_id => {
            let Some(repo_id) = runner.repo_id else {
                return AppError::forbidden(
                    "runner is not repository-scoped; re-register it for owner/repo",
                )
                .into_response();
            };
            // Older installations may already hold runners orphaned by a
            // soft-delete. Refuse those credentials even before a future
            // retirement can clean up their rows.
            match rg_db::ops::repo_ops::find_by_id(&state.db, repo_id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return AppError::unauthorized("runner repository is deleted").into_response()
                }
                Err(error) => return AppError::from(error).into_response(),
            }
            // What the runner says it holds: the job this request is about, or
            // the list it sends with a poll, a heartbeat and its stop.
            let held = match held_jobs(request.headers()) {
                Ok(held) => held,
                Err(error) => return error.into_response(),
            };
            let reported = match reported_attempt(&request) {
                Ok(reported) => reported,
                Err(error) => return error.into_response(),
            };
            if let Some(reported) = reported {
                // The registration outlives a restart, so a late report of the
                // process before it comes with the same id and token.
                match rg_db::ops::pipeline_ops::get_job_without_log(&state.db, reported.id).await {
                    Ok(Some(job))
                        if job.runner_id == Some(runner_id) && reported.is(job.id, job.attempt) => {
                    }
                    Ok(_) => return AppError::not_found("job not found").into_response(),
                    Err(error) => return AppError::from(error).into_response(),
                }
            }
            let kept_alive = match (reported, &held) {
                (Some(reported), _) => Some(as_named(&[reported])),
                (None, Some(held)) => Some(as_named(held)),
                (None, None) => kept_alive_unnamed(request.uri().path(), &runner.status),
            };
            // Valid token — also update heartbeat, unless a recent one already
            // stands (see `OPPORTUNISTIC_REFRESH_WINDOW`). The outcome travels
            // with the request instead of being dropped here: `heartbeat`
            // answers for this write, every other handler is free to ignore it.
            let due = heartbeat_write_due(
                request.uri().path(),
                runner.last_seen_at,
                chrono::Utc::now(),
            );
            let refresh = if !due {
                HeartbeatRefresh::Recent
            } else {
                let refreshed = match &kept_alive {
                    Some(jobs) => {
                        rg_db::ops::runner_ops::update_heartbeat_of_held_jobs(
                            &state.db_write,
                            runner_id,
                            jobs,
                        )
                        .await
                    }
                    None => {
                        rg_db::ops::runner_ops::update_heartbeat(&state.db_write, runner_id).await
                    }
                };
                match refreshed {
                    Ok(()) => HeartbeatRefresh::Persisted,
                    Err(error) => {
                        tracing::error!(runner_id, error = %format!("{error:#}"), "Failed to update runner heartbeat");
                        // Same predicate the `AppError` conversions use, so a dead
                        // pool — or a heartbeat write the backend refused because
                        // somebody else held the write lock — is a retryable 503 on
                        // `/heartbeat` exactly as it is on every other route,
                        // classified here, where the `DbErr` still exists. A runner
                        // told 500 stops reporting; one told 503 comes back.
                        if error
                            .downcast_ref::<sea_orm::DbErr>()
                            .is_some_and(AppError::is_db_retryable)
                        {
                            HeartbeatRefresh::Unavailable
                        } else {
                            HeartbeatRefresh::Failed
                        }
                    }
                }
            };
            if let Some(held) = &held {
                settle_jobs_not_held(&state, runner_id, held).await;
            }
            if reported.is_none() {
                // A runner that counts no attempts: what it sends of a job that is
                // another's is not read either.
                if let Some(job_id) = extract_job_id_from_path(request.uri().path()) {
                    match rg_db::ops::pipeline_ops::get_job_without_log(&state.db, job_id).await {
                        Ok(Some(job)) if job.runner_id == Some(runner_id) => {}
                        Ok(_) => return AppError::not_found("job not found").into_response(),
                        Err(error) => return AppError::from(error).into_response(),
                    }
                }
            }
            request.extensions_mut().insert(refresh);
            next.run(request).await
        }
        Ok(Some(_)) => AppError::forbidden("token does not match runner ID").into_response(),
        Ok(None) => AppError::unauthorized("invalid runner token").into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "authenticate_runner: find_by_token failed");
            AppError::from(e).into_response()
        }
    }
}

/// The jobs a request of a runner below protocol 9 keeps alive, which does not
/// say what it holds; `None` for the one it started last.
///
/// Such a runner runs one job at a time and asks for work only between two, so a
/// poll says that it has none ([`poll_scope`] takes it out of `busy`). From then
/// on only a request about the job itself speaks for it. Otherwise the job whose
/// end did not reach this server would be `running` for as long as the runner
/// lives.
fn kept_alive_unnamed(path: &str, runner_status: &str) -> Option<Vec<(i64, Option<i64>)>> {
    if let Some(job_id) = extract_job_id_from_path(path) {
        return Some(vec![(job_id, None)]);
    }
    let asks_for_work = path.trim_end_matches('/').ends_with("/jobs/poll");
    (asks_for_work || runner_status != "busy").then(Vec::new)
}

/// The attempt a request about a job is for; `None` for a request about no job,
/// and for a runner that does not count them.
fn reported_attempt(request: &Request) -> Result<Option<rg_core::ci::ClaimedJob>, AppError> {
    let Some(id) = extract_job_id_from_path(request.uri().path()) else {
        return Ok(None);
    };
    let attempt = attempt_header(request.headers())?;
    Ok(attempt.map(|attempt| rg_core::ci::ClaimedJob {
        id,
        attempt: Some(attempt),
    }))
}

fn attempt_header(headers: &HeaderMap) -> Result<Option<i64>, AppError> {
    let Some(value) = headers.get(rg_core::ci::JOB_ATTEMPT_HEADER) else {
        return Ok(None);
    };
    let attempt = value
        .to_str()
        .ok()
        .and_then(|attempt| attempt.trim().parse::<i64>().ok());
    match attempt {
        Some(attempt) => Ok(Some(attempt)),
        None => Err(AppError::bad_request(format!(
            "{} is the attempt the job was handed out with",
            rg_core::ci::JOB_ATTEMPT_HEADER
        ))),
    }
}

fn extract_job_id_from_path(path: &str) -> Option<i64> {
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    parts.find(|part| *part == "jobs")?;
    parts.next()?.parse::<i64>().ok()
}

fn extract_runner_id_from_path(path: &str) -> Option<i64> {
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    while let Some(part) = parts.next() {
        if part == "runners" {
            return parts.next()?.parse::<i64>().ok();
        }
    }
    None
}

/// DELETE /api/v1/admin/runners/:id
/// Delete a runner (admin only). A job it never started goes back to the queue;
/// one it did start ends as `failed` and is not run again by itself.
#[utoipa::path(
    delete,
    path = "/admin/runners/{id}",
    tag = "Runners",
    params(
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn delete_runner_admin(
    State(state): State<AppState>,
    InstanceAdmin(actor_id): InstanceAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Path(runner_id): Path<i64>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Read before the delete, because afterwards there is nothing left to read:
    // "runner #4 was removed" does not say which machine stopped being able to
    // take jobs, and the revocation is the half of the pair a review needs
    // most.
    let runner = match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
        Ok(Some(runner)) => runner,
        Ok(None) => return AppError::not_found("runner not found").into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "delete_runner_admin lookup failed");
            return AppError::from(e).into_response();
        }
    };
    let actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };

    match rg_db::ops::runner_ops::deregister_runner(&state.db, Some(actor_id), runner_id).await {
        Ok(Some(ended)) => {
            record_instance_credential(
                &state,
                &actor,
                "admin.delete_runner",
                InstanceResource {
                    kind: "runner",
                    id: runner.id,
                    name: &runner.name,
                },
                &headers,
                runner_details(&runner),
            )
            .await;
            settle_ended_jobs(&state, ended).await;
            (
                StatusCode::NO_CONTENT,
                Json(serde_json::json!({"deleted": true})),
            )
                .into_response()
        }
        // The lookup above and this statement are separate, so a concurrent
        // delete can take the row in between. That request owns the revocation
        // and journalled it; this one must not record a second one.
        Ok(None) => AppError::not_found("runner not found").into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "delete_runner_admin failed");
            AppError::from(e).into_response()
        }
    }
}

#[cfg(test)]
mod cache_entry_lookup_tests {
    use super::*;

    /// A failed lookup must stay distinguishable from `Ok(None)`: otherwise the
    /// download path serves an archive without its expiry and digest metadata.
    #[tokio::test]
    async fn a_closed_pool_is_not_a_missing_cache_entry() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("open lookup test database");
        db.clone().close().await.expect("close lookup test pool");

        let error = cache_entry_for_download(&db, 1, "cache-key")
            .await
            .expect_err("a closed pool must not become an absent cache entry");

        assert_eq!(
            error.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a failed cache-entry lookup must be retryable, not a cache miss"
        );
    }
}

#[cfg(test)]
mod poll_job_delivery_tests {
    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// The one call of `callee` inside `function`.
    fn only_call(
        source: &str,
        function: &str,
        callee: &str,
    ) -> Result<rust_source::CallSite, String> {
        let calls = rust_source::production_function_call_sites(source, function, &[callee]);
        match calls.as_slice() {
            [call] => Ok(*call),
            _ => Err(format!(
                "expected one production `{callee}` in `{function}`, found {}",
                calls.len()
            )),
        }
    }

    fn claim_is_the_last_await_before_delivery(source: &str) -> Result<(), String> {
        let code = rust_source::production_rust_code_only(source);

        // The irreversible write lives in a task of its own, which puts the job
        // back when nobody is there to be answered.
        let assigned = only_call(source, "claim_to_its_end", "assign_job_with_mask_snapshot")?;
        let put_back = only_call(source, "claim_to_its_end", "hand_back_unstarted_job")?;
        if put_back.open_paren < assigned.open_paren {
            return Err("the job is put back before it is claimed".to_string());
        }

        // The helper starts that task and waits for its outcome: its last await,
        // so nothing fallible runs after the claim before the helper returns.
        let claim = only_call(source, "claim_dispatched_job", "claim_to_its_end")?;
        only_call(source, "claim_dispatched_job", "spawn_in_request_context")?;
        let helper_end = code[claim.open_paren..]
            .find("\n}\n")
            .map(|end| claim.open_paren + end)
            .ok_or("`claim_dispatched_job` has no end")?;
        let helper_awaits = code[claim.open_paren..helper_end].matches(".await").count();
        if helper_awaits != 1 {
            return Err(format!(
                "expected only the claim's own await in `claim_dispatched_job`, found \
                 {helper_awaits} after runners.rs:{}",
                claim.line
            ));
        }
        for function in ["poll_job", "prepare_dispatch", "claim_dispatched_job"] {
            if !rust_source::production_function_call_sites(
                source,
                function,
                &["assign_job_with_mask_snapshot"],
            )
            .is_empty()
            {
                return Err(format!(
                    "`{function}` claims the job itself instead of through `claim_to_its_end`"
                ));
            }
        }

        // `poll_job` prepares the whole body first, claims, and hands the
        // prepared body over with no await in between.
        let prepared = only_call(source, "poll_job", "prepare_dispatch")?;
        let claimed = only_call(source, "poll_job", "claim_dispatched_job")?;
        if prepared.open_paren >= claimed.open_paren {
            return Err("the response is prepared after the irreversible claim".to_string());
        }
        let responses = code.matches("let resp = PollJobResponse {").count();
        if responses != 1 {
            return Err(format!(
                "expected one production PollJobResponse construction, found {responses}"
            ));
        }

        let return_marker = "return Ok((StatusCode::OK, Json(resp)))";
        let Some(relative_return) = code[claimed.open_paren..].find(return_marker) else {
            return Err(format!(
                "the successful response is not returned after the claim at runners.rs:{}",
                claimed.line
            ));
        };
        // The deadline of the poll covers the preparation and not the claim: the
        // last one set is set on what prepares the response, and is over by then.
        let deadlines = rust_source::production_function_call_sites(
            source,
            "poll_job",
            &["timeout_at", "timeout"],
        );
        let preparation = deadlines
            .iter()
            .map(|deadline| deadline.open_paren)
            .max()
            .filter(|at| *at > prepared.open_paren && *at < claimed.open_paren)
            .ok_or("the preparation has no deadline of its own")?;
        if !code[preparation..].starts_with("(deadline, prepare)") {
            return Err("a deadline is set around the claim or after it".to_string());
        }
        let delivery_at = claimed.open_paren + relative_return;
        let awaits = code[claimed.open_paren..delivery_at]
            .match_indices(".await")
            .count();
        if awaits != 1 {
            return Err(format!(
                "expected only the claim's own await before delivery, found {awaits} awaits after runners.rs:{}",
                claimed.line
            ));
        }
        Ok(())
    }

    /// A long-poll future is dropped when the client disconnects. Once
    /// `assign_job_with_mask_snapshot` commits, no fallible async work may remain
    /// between that point of no return and handing the prepared body to Axum, or
    /// the runner is refused a job that is already its own.
    #[test]
    fn poll_job_claim_is_the_last_await_before_delivery() {
        claim_is_the_last_await_before_delivery(include_str!("runners.rs"))
            .unwrap_or_else(|error| panic!("{error}"));
    }

    /// The shape the guard holds, written small, so each mutation below is
    /// one edit away from it.
    const FIXED: &str = r#"
pub async fn poll_job() {
    let prepare = async { prepare_dispatch().await };
    let (resp, mask) = timeout_at(deadline, prepare).await??;
    if claim_dispatched_job(mask).await? {
        return Ok((StatusCode::OK, Json(resp)));
    }
}

async fn prepare_dispatch() {
    let stage = get_stage_by_id().await;
    let resp = PollJobResponse {};
}

async fn claim_dispatched_job() {
    spawn_in_request_context(claim_to_its_end());
    match claimed.await {}
}

async fn claim_to_its_end() {
    let claimed = assign_job_with_mask_snapshot().await;
    hand_back_unstarted_job().await;
}
"#;

    #[test]
    fn guard_accepts_the_fixed_shape() {
        claim_is_the_last_await_before_delivery(FIXED).unwrap();
    }

    /// Mutation proofs: each one breaks a different half of the contract
    /// while every call and the successful return are still present.
    #[test]
    fn guard_rejects_a_claim_moved_back_above_preparation() {
        let mutated = FIXED.replace(
            "    let prepare = async { prepare_dispatch().await };\n    let (resp, mask) = timeout_at(deadline, prepare).await??;\n    if claim_dispatched_job(mask).await? {",
            "    if claim_dispatched_job(mask).await? {\n    let prepare = async { prepare_dispatch().await };\n    let (resp, mask) = timeout_at(deadline, prepare).await??;",
        );
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "claiming before the response is prepared must fail the guard"
        );
    }

    #[test]
    fn guard_rejects_async_work_after_the_claim_inside_the_helper() {
        let mutated = FIXED.replace(
            "match claimed.await {}",
            "match claimed.await {}\n    record_claim().await;",
        );
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "an await after the claim inside `claim_dispatched_job` must fail the guard"
        );
    }

    #[test]
    fn guard_rejects_a_claim_made_in_poll_job_itself() {
        let mutated = FIXED.replace(
            "let prepare = async {",
            "match assign_job_with_mask_snapshot().await {}\n    let prepare = async {",
        );
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "a second, direct claim in `poll_job` must fail the guard"
        );
    }

    #[test]
    fn guard_rejects_a_deadline_around_the_claim() {
        let mutated = FIXED.replace(
            "if claim_dispatched_job(mask).await? {",
            "if timeout_at(deadline, claim_dispatched_job(mask)).await?? {",
        );
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "a claim cut short by the deadline of the poll must fail the guard"
        );
    }

    #[test]
    fn guard_rejects_a_claim_that_ends_with_the_request() {
        let mutated = FIXED.replace(
            "spawn_in_request_context(claim_to_its_end());",
            "claim_to_its_end().await;",
        );
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "a claim that is dropped with its request must fail the guard"
        );
    }

    #[test]
    fn guard_rejects_a_claim_nobody_takes_back() {
        let mutated = FIXED.replace("    hand_back_unstarted_job().await;\n", "");
        assert_ne!(mutated, FIXED, "the mutation did not apply");
        assert!(
            claim_is_the_last_await_before_delivery(&mutated).is_err(),
            "a job whose runner has left must be put back"
        );
    }
}

#[cfg(test)]
mod cache_path_error_tests {
    use super::*;

    /// The archive lives at `_ci_cache/<repo_id>/<sha256-of-cache-key>.tar`
    /// under `repo_root` — derived inside the handler, never echoed back — so a
    /// cache failure carrying only an errno names nothing an operator can act
    /// on. The runner half of this directory has said so since a42e694; the
    /// server half used to answer `Permission denied (os error 13)`.
    #[test]
    fn cache_failure_names_the_path_and_the_shared_remedy() {
        let temp = tempfile::tempdir().unwrap();
        // A regular file where `_ci_cache/` belongs fails directory creation
        // deterministically, independent of the uid the tests run as.
        let blocker = temp.path().join("_ci_cache");
        std::fs::write(&blocker, "not a directory").unwrap();
        let directory = blocker.join("7");
        let error = std::fs::create_dir_all(&directory).unwrap_err();

        let AppError::InternalError(rendered) =
            cache_path_error("CI cache directory", &directory, &error)
        else {
            panic!("a filesystem failure on the cache path must stay a 500");
        };

        assert!(
            rendered.contains(&directory.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("CI cache directory"), "{rendered}");
        // Byte-identical to what the runner writes into the job log, so one
        // mis-owned bind-mount never yields two different remedies.
        assert!(rendered.contains("_ci_cache/<repo_id>/"), "{rendered}");
    }
}

#[cfg(test)]
mod cache_upload_staging_tests {
    use super::*;
    use axum::body::Bytes;
    use std::convert::Infallible;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// The defect this route carried: a declared gigabyte that was also a
    /// gigabyte of heap per concurrent runner. Asserted over the source because
    /// no behavioural test can tell a spooled gigabyte from a buffered one
    /// without actually sending one — and the way back is a one-line change of
    /// the handler's parameter type.
    #[test]
    fn production_upload_path_keeps_the_archive_out_of_one_heap_buffer() {
        let source = include_str!("runners.rs");
        let production = rust_source::production_rust_code_with_doc_comments(source);
        let handler = production
            .split_once("pub async fn upload_cache(")
            .expect("cache upload handler")
            .1
            .split_once("/// The job named by `{job_id}`")
            .expect("handler end marker")
            .0;

        assert!(
            handler.contains("body: Body,"),
            "the cache upload must take a streaming body, not a buffering extractor"
        );
        assert!(
            handler.contains("stage_cache_archive("),
            "the cache upload must spool its body instead of collecting it"
        );
        assert!(
            !handler.contains("body.len()") && !handler.contains("body.as_ref()"),
            "reading the whole body's length or bytes means it is buffered again"
        );
    }

    #[tokio::test]
    async fn request_chunks_are_spooled_and_digested_in_one_pass() {
        let directory = tempfile::tempdir().unwrap();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"first-")),
            Ok::<_, Infallible>(Bytes::from_static(b"second")),
        ]));

        let staged = stage_cache_archive(body, directory.path(), 12)
            .await
            .unwrap();

        assert_eq!(staged.len, 12);
        // The digest the row records must be the digest of the bytes on disk —
        // the download path refuses the archive when the two disagree.
        assert_eq!(staged.sha256, cache_content_hash(b"first-second"));
        let path = staged.path.to_path_buf();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"first-second");
        drop(staged);
        assert!(!path.exists(), "TempPath must retire the cache spool");
    }

    #[tokio::test]
    async fn chunked_transport_overflow_is_413_and_leaves_no_spool() {
        let directory = tempfile::tempdir().unwrap();
        let chunks = futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"123")),
            Ok::<_, Infallible>(Bytes::from_static(b"45")),
        ]);
        let limited = Body::new(http_body_util::Limited::new(Body::from_stream(chunks), 4));

        let error = stage_cache_archive(limited, directory.path(), 10)
            .await
            .unwrap_err();

        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            error
                .to_string()
                .contains("configured 10-byte request limit"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            0,
            "a refused chunked upload left a spool behind"
        );
    }

    /// The handler's own backstop, for a chunked body the transport layer never
    /// got a `Content-Length` to refuse in advance.
    #[tokio::test]
    async fn a_body_over_the_handler_ceiling_is_413_and_leaves_no_spool() {
        let directory = tempfile::tempdir().unwrap();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"1234")),
            Ok::<_, Infallible>(Bytes::from_static(b"5678")),
        ]));

        let error = stage_cache_archive(body, directory.path(), 6)
            .await
            .unwrap_err();

        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            0,
            "a refused oversized upload left a spool behind"
        );
    }

    /// Peak resident set size of this process so far, in bytes.
    ///
    /// The *peak*, not the current one: a body that was collected and then
    /// dropped is back off the books by the time the call returns — a large
    /// allocation goes back to the kernel on free — so a reading taken
    /// afterwards cannot tell a spool from a buffer. `VmHWM` is the high-water
    /// mark, which is exactly the number the defect moves.
    fn peak_resident_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))?
            .strip_prefix("VmHWM:")?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    /// The measurement the fix exists for: a cache-sized upload must not become
    /// a cache-sized allocation.
    ///
    /// Asserted rather than assumed, because every other test here would pass
    /// just as well against the buffering handler — a `Bytes` body is correct,
    /// it is only expensive, and the expense is invisible to any assertion about
    /// status codes or bytes on disk. The stream hands over a quarter of a
    /// gigabyte in 1 MiB frames that all share one allocation (cloning `Bytes`
    /// is a refcount), so what the process grows by is what the *handler* kept.
    #[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/self/status")]
    #[tokio::test]
    async fn a_large_upload_does_not_grow_the_process_by_its_own_size() {
        const FRAME: usize = 1024 * 1024;
        const FRAMES: usize = 256;

        let directory = tempfile::tempdir().unwrap();
        let frame = Bytes::from(vec![b'c'; FRAME]);
        let body = Body::from_stream(futures::stream::iter(
            std::iter::repeat_n(frame, FRAMES).map(Ok::<_, Infallible>),
        ));

        let before = peak_resident_bytes().expect("no /proc/self/status to measure against");
        let staged = stage_cache_archive(body, directory.path(), FRAME * FRAMES)
            .await
            .unwrap();
        let after = peak_resident_bytes().expect("no /proc/self/status to measure against");

        assert_eq!(staged.len as usize, FRAME * FRAMES);
        let grew = after.saturating_sub(before);
        let ceiling = (FRAME * FRAMES / 4) as u64;
        assert!(
            grew < ceiling,
            "a {} MiB upload grew the process by {} MiB — the body is being collected, not spooled",
            FRAME * FRAMES / (1024 * 1024),
            grew / (1024 * 1024)
        );
    }

    /// The handler's ceiling and the one the router layers have to be one
    /// number: the handler's backstop is meaningless if it sits above the
    /// transport limit, and misleading if it sits below.
    #[test]
    fn the_ceiling_is_the_one_the_route_table_layers() {
        let routes = include_str!("../routes.rs");
        assert!(
            rust_source::production_rust_code_only(routes).contains(
                "Wrap::runner_auth_with_body_limit(state, api::runners::archive_max_bytes(state))"
            ),
            "the cache route must layer the ceiling this module reads, not a literal beside it"
        );
    }
}

#[cfg(test)]
mod action_baseline;
