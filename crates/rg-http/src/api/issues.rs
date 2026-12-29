//! REST API handlers for Issues and Issue Comments.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::api::repo_access::{self, RepoAuthRead, RepoRead, RepoWrite};
use crate::api::user_ref::UserRef;
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::AppState;
use rg_db::ops::comment_kind::CommentKind;

// ── Request / Response types ────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateIssueRequest {
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// Numeric assignee user id. Naming the key at all, `null` included, takes
    /// write access to the repository — the same rule as `PATCH`.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub assignee_id: Option<Option<i64>>,
    /// The same field named by username (or id as a string), following the
    /// exact same rules as `PATCH`.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub assignee: Option<Option<String>>,
    #[serde(default)]
    pub milestone_id: Option<i64>,
    /// The `file_name` of the issue template this was started from. When
    /// `labels` is absent, the issue gets the template's.
    #[serde(default)]
    pub template: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateIssueRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    // `null` clears the field; an absent key leaves it alone. See
    // `crate::api::clearable` for why the attribute is load-bearing.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub assignee_id: Option<Option<i64>>,
    /// The same field, named the way a person knows the human: a username, an
    /// e-mail, or the id as a string.
    ///
    /// `assignee_id` alone was a dead end for anything without the web app's
    /// dropdown — an API client, and the MCP agent this instance ships for,
    /// would have to obtain a number, and this instance publishes no endpoint
    /// that turns a name into one (card_e6e65ef58404). `null` clears the
    /// assignee here exactly as it does through `assignee_id`.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub assignee: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub milestone_id: Option<Option<i64>>,
}

#[derive(Deserialize)]
pub struct CreateCommentRequest {
    pub body: String,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    /// `open`, `closed`, or `all`. Absent lists every issue; anything else is
    /// a `400` (card_8d29eeb02ee1).
    #[param(schema_with = crate::api::list_state::issue_states)]
    pub state: Option<String>,
    /// The legacy label filter: one string, split on commas.
    ///
    /// Kept for the clients that already spell it this way. It cannot address a
    /// label whose own name contains a comma — [`label_filter`] says why, and
    /// the repeated `label` key is the spelling that can.
    #[serde(default)]
    pub labels: Option<String>,
    /// Filter to issues assigned to this milestone id. A milestone from another
    /// repository matches no issues here, identical to a nonexistent id.
    #[serde(default)]
    pub milestone_id: Option<i64>,
    #[serde(flatten)]
    #[param(ignore)]
    pub pagination: PaginationParams,
}

/// The label names a list request is filtering on, in the order given.
///
/// Two spellings reach this handler. `label` may be repeated, and each
/// occurrence carries exactly ONE name, verbatim; `labels` is the older single
/// string split on commas.
///
/// A comma is legal inside a label name — `rg_core::label::create_label` refuses
/// only an empty one — so the comma-separated spelling cannot address a label
/// called `release, urgent` at all. Percent-encoding the comma does not rescue
/// it either: `%2C` is decoded back to `,` before the handler sees the value,
/// and the split then reads one name as two. Where both of those names happen to
/// exist as labels of their own, the request does not even fail — it answers
/// `200` with the intersection of two labels nobody asked for.
///
/// So the repeated key wins outright when it is present, rather than being
/// merged into the legacy list: a client that knows the unambiguous spelling is
/// not asking for the ambiguous one at the same time.
pub(super) fn label_filter(raw_query: &[(String, String)], legacy: Option<&str>) -> Vec<String> {
    let structural: Vec<String> = raw_query
        .iter()
        .filter(|(key, _)| key == "label")
        .map(|(_, value)| value.clone())
        // No label can be named the empty string, so `?label=` asks for nothing
        // rather than for a row that cannot exist. Trimming is deliberately not
        // done here: `create_label` stores the name as given, and only the
        // verbatim value can address one that carries outer whitespace.
        .filter(|value| !value.is_empty())
        .collect();
    if !structural.is_empty() {
        return structural;
    }

    legacy
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

#[derive(Serialize)]
pub struct IssueResponse {
    #[serde(flatten)]
    pub issue: rg_core::issue::IssueWithLabels,
    pub author: Option<String>,
    /// When the author is a bot, the person it acts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    /// The assignee's username, so a client can show who an issue is on
    /// without a lookup endpoint it does not have. `None` both when the issue
    /// is unassigned and when the assigned account no longer resolves — the
    /// number stays in `assignee_id` either way.
    pub assignee: Option<String>,
    /// Who the issue was assigned to on the platform it was imported from —
    /// bylines, not local accounts (card_f6c67a05c6b0). Answered on the issue
    /// itself, left out of listings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub original_assignees: Vec<ImportedPerson>,
    /// The number of the pull request whose merge closed the issue. Absent from
    /// one that is open or was closed by hand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_by_pull_number: Option<i64>,
    /// The issue's page in the web app, when `external_url` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    /// Whether the author is a person who can write to the repository — the
    /// people whose text an agent run trusts (ADR-0001 D7). `false` for an
    /// issue imported from another platform, whose real author is no local
    /// account. Answered on the issue itself, left out of listings: the page
    /// warns before an assignment hands a stranger's text to an agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_can_write: Option<bool>,
}

/// A person an imported issue or pull request named on its source: a login on
/// a platform, never an account here.
#[derive(Serialize)]
pub struct ImportedPerson {
    pub login: String,
    pub service: String,
}

/// The people `object` named on its source, by role: who it was assigned to,
/// and — for a pull request — whose review it asked for.
pub(crate) async fn imported_people(
    db: &sea_orm::DatabaseConnection,
    object: rg_db::ops::imported_assignment_ops::AssignedObject,
) -> Result<(Vec<ImportedPerson>, Vec<ImportedPerson>), AppError> {
    let mut assignees = Vec::new();
    let mut reviewers = Vec::new();
    for row in rg_db::ops::imported_assignment_ops::list_for(db, object)
        .await
        .map_err(AppError::from)?
    {
        let person = ImportedPerson {
            login: row.login,
            service: row.service,
        };
        match row.role.as_str() {
            "requested_reviewer" => reviewers.push(person),
            _ => assignees.push(person),
        }
    }
    Ok((assignees, reviewers))
}

impl IssueResponse {
    fn linked(mut self, links: &crate::html_url::Links<'_>) -> Self {
        self.html_url = links.issue(self.issue.issue.number);
        self
    }
}

/// List valid Markdown issue templates from the repository default branch.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issue_templates",
    tag = "Issues",
    responses(
        (status = 200, description = "Gitea-compatible issue templates", body = serde_json::Value),
        (status = 401, description = "Authentication required", body = serde_json::Value),
    ),
)]
pub async fn list_issue_templates(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> impl IntoResponse {
    let path = state.repo_root.join(format!("{owner}/{repo}.git"));
    let default_branch = repo_model.default_branch;
    match tokio::task::spawn_blocking(move || {
        rg_core::issue_template::discover_issue_templates(&path, &default_branch)
    })
    .await
    {
        Ok(Ok(discovery)) => {
            for (file, error) in discovery.errors {
                tracing::warn!(%file, %error, "ignored invalid issue template");
            }
            (StatusCode::OK, Json(discovery.templates)).into_response()
        }
        Ok(Err(error)) => AppError::from(error).into_response(),
        Err(error) => AppError::internal(error).into_response(),
    }
}

/// Read `.gitea`/`.github` issue chooser configuration.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issue_config",
    tag = "Issues",
    responses((status = 200, body = serde_json::Value)),
)]
pub async fn get_issue_config(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> impl IntoResponse {
    let path = state.repo_root.join(format!("{owner}/{repo}.git"));
    let default_branch = repo_model.default_branch;
    match tokio::task::spawn_blocking(move || {
        rg_core::issue_template::read_issue_config(&path, &default_branch)
    })
    .await
    {
        Ok(Ok(config)) => (StatusCode::OK, Json(config)).into_response(),
        Ok(Err(error)) => AppError::from(error).into_response(),
        Err(error) => AppError::internal(error).into_response(),
    }
}

#[derive(Serialize)]
pub struct IssueConfigValidation {
    valid: bool,
    message: String,
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issue_config/validate",
    tag = "Issues",
    responses((status = 200, body = serde_json::Value)),
)]
pub async fn validate_issue_config(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> impl IntoResponse {
    let path = state.repo_root.join(format!("{owner}/{repo}.git"));
    let default_branch = repo_model.default_branch;
    match tokio::task::spawn_blocking(move || {
        rg_core::issue_template::read_issue_config(&path, &default_branch)
    })
    .await
    {
        Ok(Ok(_)) => Json(IssueConfigValidation {
            valid: true,
            message: String::new(),
        })
        .into_response(),
        // Telling the caller *why* the config is invalid is this endpoint's
        // entire job, so it must not drop the inner cause (card_a997f30c142c).
        // Storage failures carry no InvalidRequest marker and must stay 5xx
        // rather than masquerading as a bad repository-owned config.
        Ok(Err(error))
            if error
                .downcast_ref::<rg_core::error::InvalidRequest>()
                .is_some() =>
        {
            Json(IssueConfigValidation {
                valid: false,
                message: format!("{error:#}"),
            })
            .into_response()
        }
        Ok(Err(error)) => AppError::from(error).into_response(),
        Err(error) => AppError::internal(error).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pull_request_template",
    tag = "Pull Requests",
    responses(
        (status = 200, body = serde_json::Value),
        (status = 204, description = "No pull request template"),
    ),
)]
pub async fn get_pull_request_template(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> impl IntoResponse {
    let path = state.repo_root.join(format!("{owner}/{repo}.git"));
    let default_branch = repo_model.default_branch;
    match tokio::task::spawn_blocking(move || {
        rg_core::issue_template::read_pull_request_template(&path, &default_branch)
    })
    .await
    {
        Ok(Ok(Some(template))) => (StatusCode::OK, Json(template)).into_response(),
        Ok(Ok(None)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => AppError::from(error).into_response(),
        Err(error) => AppError::internal(error).into_response(),
    }
}

#[derive(Serialize)]
pub struct CommentResponse {
    #[serde(flatten)]
    pub comment: rg_db::entities::issue_comment::Model,
    pub author: Option<String>,
    /// When the author is a bot, the person it acts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    /// The comment on its issue's page in the web app, when `external_url` is
    /// set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    /// The files uploaded into the comment, as its `/assets` lists them.
    pub attachments: Vec<super::attachments::AttachmentResponse>,
    /// Who reacted to it, summed up for the caller.
    pub reactions: Vec<super::reactions::ReactionSummary>,
}

impl CommentResponse {
    fn linked(mut self, links: &crate::html_url::Links<'_>, issue_number: i64) -> Self {
        self.html_url = links.issue_comment(issue_number, self.comment.id);
        self
    }
}

// ── Issue handlers ──────────────────────────────────────────────────────

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("label" = Option<Vec<String>>, Query, description = "Filter by label name, one name per occurrence — repeat the key to AND several. Unlike `labels`, a comma inside a name is part of that name and not a separator. Wins over `labels` when both are given."),
        ListQuery,
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_issues(
    State(state): State<AppState>,
    RepoRead { repo: repo_model }: RepoRead,
    Path((owner, repo)): Path<(String, String)>,
    // The repeated `label` key cannot come in through `ListQuery`: that struct
    // reaches serde behind a `#[serde(flatten)]`, and the flattened form only
    // ever hands out one string per key. The raw pair list is where a repeated
    // key survives as a repeat.
    Query(raw_query): Query<Vec<(String, String)>>,
    Query(params): Query<ListQuery>,
) -> impl IntoResponse {
    let state_filter = match rg_core::list_state::parse_or(
        params.state.as_deref(),
        rg_core::list_state::ALL,
        &rg_core::list_state::ISSUE_STATES,
    ) {
        Ok(state) => state,
        Err(error) => return AppError::from(error).into_response(),
    };
    let pagination = params.pagination.clamp();

    let label_names = label_filter(&raw_query, params.labels.as_deref());
    if !label_names.is_empty() {
        return match rg_core::issue::list_issues_filtered_by_labels(
            &state.db,
            repo_model.id,
            state_filter,
            params.milestone_id,
            &label_names,
            pagination.offset(),
            pagination.limit(),
        )
        .await
        {
            Ok((data, total)) => {
                let links = crate::html_url::Links::new(&state, &owner, &repo);
                let data = match issues_with_authors(&state.db, data).await {
                    Ok(data) => data
                        .into_iter()
                        .map(|issue| issue.linked(&links))
                        .collect::<Vec<_>>(),
                    Err(error) => return error.into_response(),
                };
                (
                    StatusCode::OK,
                    Json(PaginatedResponse::new(data, &pagination, total as u64)),
                )
                    .into_response()
            }
            Err(e) => AppError::from(e).into_response(),
        };
    }

    match rg_core::issue::list_issues_paginated(
        &state.db,
        repo_model.id,
        state_filter,
        params.milestone_id,
        pagination.offset(),
        pagination.limit(),
    )
    .await
    {
        Ok((data, total)) => {
            let links = crate::html_url::Links::new(&state, &owner, &repo);
            let data = match issues_with_authors(&state.db, data).await {
                Ok(data) => data
                    .into_iter()
                    .map(|issue| issue.linked(&links))
                    .collect::<Vec<_>>(),
                Err(error) => return error.into_response(),
            };
            (
                StatusCode::OK,
                Json(PaginatedResponse::new(data, &pagination, total as u64)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues/{number}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_issue(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repository }: RepoRead,
) -> impl IntoResponse {
    match rg_core::issue::get_issue(&state.db, repository.id, number).await {
        Ok(issue) => {
            // An agent run reads the issue's text only when the issue is its
            // own or its author can write (card_f913f12a2bce).
            let issue = match rg_core::agent::trust::RunReader::for_request(
                &state.db,
                &repository,
                [issue.author_id],
            )
            .await
            {
                Ok(Some(reader)) => reader.issue(issue),
                Ok(None) => issue,
                Err(error) => return AppError::from(error).into_response(),
            };
            let issue_id = issue.id;
            let author_can_write = if issue.original_author.is_some() {
                false
            } else {
                match rg_core::agent::trust::trusted_authors(
                    &state.db,
                    &repository,
                    [issue.author_id],
                )
                .await
                {
                    Ok(trusted) => trusted.contains(&issue.author_id),
                    Err(error) => return AppError::from(error).into_response(),
                }
            };
            let mut issue = match issue_with_author(&state.db, issue).await {
                Ok(issue) => issue.linked(&crate::html_url::Links::new(&state, &owner, &repo)),
                Err(error) => return error.into_response(),
            };
            match imported_people(
                &state.db,
                rg_db::ops::imported_assignment_ops::AssignedObject::Issue(issue_id),
            )
            .await
            {
                Ok((assignees, _)) => issue.original_assignees = assignees,
                Err(error) => return error.into_response(),
            }
            issue.author_can_write = Some(author_can_write);
            (StatusCode::OK, Json(issue)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Resolve a milestone id against the repository the route was authorized for.
///
/// The id is a global `milestones` primary key wherever it arrives — in the
/// path (`/milestones/{id}`) and in the request body of `create_issue` /
/// `update_issue`, `create_pr` and `update_pr` alike — while the gate above it only ever proves something
/// about `{owner}/{name}`. Attaching an issue to a foreign milestone is a write
/// into someone else's repository — their milestone counts and lists an issue
/// that is not theirs — and the ids are guessable, private repositories
/// included.
///
/// A mismatch answers 404 rather than 403: a 403 would still confirm that the
/// id exists, which is most of what an id-walking caller wants to learn.
///
/// The three `/milestones/{id}` routes each used to spell this comparison
/// inline. One named helper is the form `global_id_anchor_guard` can read, so a
/// fourth route that forgets it now fails the build rather than review.
pub(super) async fn milestone_in_repo(
    state: &AppState,
    repo_id: i64,
    milestone_id: i64,
) -> Result<rg_db::entities::milestone::Model, AppError> {
    match rg_db::ops::milestone_ops::find_by_id(&state.db, milestone_id).await {
        Ok(Some(m)) if m.repo_id == repo_id => Ok(m),
        Ok(_) => Err(AppError::not_found("milestone not found".to_string())),
        Err(e) => Err(AppError::from(e)),
    }
}

/// Resolve an `assignee_id` taken from a *request body* against the repository
/// the route was authorized for — the same sub-class as
/// [`require_milestone_in_repo`], and the last field on this route that was
/// still written unexamined.
///
/// The id is global and was going straight into `issue.assignee_id`, so the
/// row could name a user that does not exist, or one who cannot see the
/// repository they are now assigned in. The impact is narrower than the
/// milestone's — this is not a write into someone else's repository, and no
/// notification path reaches an assignee — but the result is a phantom name in
/// the UI and a foreign key pointing at nothing.
///
/// A user who cannot read the repository answers 404 rather than 403, for the
/// same reason the milestone does: a 403 would confirm the account exists.
async fn require_assignee_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    assignee_id: i64,
) -> Result<(), AppError> {
    match rg_db::ops::user_ops::find_by_id(&state.db, assignee_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(AppError::not_found("user not found".to_string())),
        Err(e) => return Err(AppError::from(e)),
    }
    // The gate's predicate form, not `check_read_for`: this is not the caller
    // being let through, it is a *third party* being resolved, so the answer
    // has to be foldable into "no such assignee here" rather than becoming this
    // request's 401/403.
    match repo_access::may_read(state, repo, Some(assignee_id)).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(AppError::not_found("user not found".to_string())),
        Err(e) => Err(e),
    }
}

/// Resolve `assignee_id` / `assignee` from an issue create or update body and
/// verify that the target account can read the repository.
///
/// One assignee, named once: sending both keys is refused with `400`.
async fn resolve_requested_assignee(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    assignee_id: Option<Option<i64>>,
    assignee: Option<Option<String>>,
) -> Result<Option<Option<i64>>, AppError> {
    let assignee_id = match (assignee_id, assignee) {
        (Some(_), Some(_)) => {
            return Err(AppError::bad_request(
                "name the assignee once: send `assignee` or `assignee_id`, not both",
            ));
        }
        // A named assignee becomes the id the rest of this route already
        // handles. `null` clears, exactly as it does through `assignee_id`,
        // and needs no resolving.
        (None, Some(Some(identifier))) => {
            let user = UserRef::from_identifier(&identifier)
                .resolve(&state.db)
                .await
                .map_err(AppError::from)?;
            Some(Some(user.id))
        }
        (None, Some(None)) => Some(None),
        (assignee_id, None) => assignee_id,
    };

    // `Some(None)` clears (or leaves unassigned) and needs no resolving —
    // there is no id to check.
    if let Some(Some(id)) = assignee_id {
        require_assignee_in_repo(state, repo, id).await?;
    }
    Ok(assignee_id)
}

/// The labels an issue started from `template` gets.
async fn template_labels(
    state: &AppState,
    owner: &str,
    repo: &str,
    repo_model: &rg_db::entities::repository::Model,
    template: String,
) -> Result<Vec<String>, AppError> {
    let path = state.repo_root.join(format!("{owner}/{repo}.git"));
    let default_branch = repo_model.default_branch.clone();
    let template = tokio::task::spawn_blocking(move || {
        rg_core::issue_template::read_issue_template(&path, &default_branch, &template)
    })
    .await
    .map_err(AppError::internal)?
    .map_err(AppError::from)?;
    rg_core::label::service::known_label_names(&state.db, repo_model.id, template.labels)
        .await
        .map_err(AppError::from)
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value, description = "`{title, body, labels, assignee, assignee_id, milestone_id, template}`. `labels`, `milestone_id`, `assignee` and `assignee_id` take write access to the repository; send `assignee` or `assignee_id`, not both"),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Write access required for labels, milestone or assignee", body = serde_json::Value),
        (status = 404, description = "Repository, milestone or assignee not found", body = serde_json::Value),
    ),
)]
pub async fn create_issue(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(req): Json<CreateIssueRequest>,
) -> impl IntoResponse {
    // An agent run may never assign an issue (even to null) or bypass label
    // validation via an issue template; its live profile permission, repository
    // ownership, active state and per-run ceiling are enforced in `rg_core`.
    if rg_core::auth::credential_context::current()
        .and_then(|credential| credential.agent_run_attempt_id)
        .is_some()
    {
        if req.assignee.is_some() || req.assignee_id.is_some() {
            return AppError::forbidden("an agent run cannot assign an issue").into_response();
        }
        if req.template.is_some() {
            return AppError::forbidden("an agent run cannot use issue templates").into_response();
        }
    }

    // Filing an issue on read access is deliberate; deciding its labels,
    // assignee and milestone is not. `update_issue` already keeps those behind
    // `can_write` — create must enforce the exact same gate before resolving
    // any management field or creating the issue.
    if req.labels.is_some()
        || req.milestone_id.is_some()
        || req.assignee_id.is_some()
        || req.assignee.is_some()
    {
        match repo_access::may_write(&state, &repo_model, Some(user_id)).await {
            Ok(true) => {}
            Ok(false) => return AppError::forbidden("write access required").into_response(),
            Err(e) => return e.into_response(),
        }
    }

    if let Some(milestone_id) = req.milestone_id {
        if let Err(e) = milestone_in_repo(&state, repo_model.id, milestone_id).await {
            return e.into_response();
        }
    }

    let assignee_id = match resolve_requested_assignee(
        &state,
        &repo_model,
        req.assignee_id,
        req.assignee,
    )
    .await
    {
        Ok(assignee_id) => assignee_id.flatten(),
        Err(e) => return e.into_response(),
    };

    // A template's labels are the repository's own choice — whoever can push to
    // its default branch wrote them there — so they need no write access from
    // the reporter. That is why they are read here, by the template's name, and
    // not taken from the request.
    let created = match (req.labels, req.template) {
        (None, Some(template)) => {
            let template_labels =
                match template_labels(&state, &owner, &repo, &repo_model, template).await {
                    Ok(labels) => labels,
                    Err(e) => return e.into_response(),
                };
            rg_core::issue::create_issue_with_template_labels(
                &state.db_pools(),
                repo_model.id,
                user_id,
                req.title,
                req.body,
                template_labels,
                req.milestone_id,
                assignee_id,
                Some(&state.agent_run_launcher()),
            )
            .await
        }
        (labels, _) => {
            rg_core::issue::create_issue(
                &state.db_pools(),
                repo_model.id,
                user_id,
                req.title,
                req.body,
                labels,
                req.milestone_id,
                assignee_id,
                Some(&state.agent_run_launcher()),
            )
            .await
        }
    };

    match created {
        Ok(issue) => {
            // Counted by `issue::service::insert_with_repo_number`, not here:
            // the import subsystem files issues through the same allocator and
            // has no handler of its own, so a producer sitting on this branch
            // saw only the ones a human typed.
            let issue = match issue_with_author(&state.db, issue).await {
                Ok(issue) => issue.linked(&crate::html_url::Links::new(&state, &owner, &repo)),
                Err(error) => return error.into_response(),
            };
            (StatusCode::CREATED, Json(issue)).into_response()
        }
        // The service marks its one client-side outcome (an empty title) with
        // `InvalidRequest`; the blanket `bad_request` called a failed insert or a
        // dead connection a malformed request too, so nothing was ever retried.
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/issues/{number}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
/// The route table declares this `RepoWrite` — that is what a stranger needs —
/// while the handler takes [`RepoAuthRead`]: an issue's own author may edit the
/// title and body of their issue without write access to the repository. The
/// declaration states the level owed to an arbitrary caller; the widening for
/// one specific person is decided below, against the same gate.
pub async fn update_issue(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(req): Json<UpdateIssueRequest>,
) -> impl IntoResponse {
    let existing = match rg_core::issue::get_issue(&state.db, repo_model.id, number).await {
        Ok(issue) => issue,
        Err(e) => return AppError::from(e).into_response(),
    };

    // Read access is already proven by the extractor. What is left is the
    // widening: write access, or authorship of this very issue and nothing
    // that only a writer may set.
    //
    // A permission check that could not run is not a permission check that
    // said "no": `unwrap_or(false)` answered 403 while the database was down,
    // sending the client off to re-issue a token that was never the problem.
    let can_write = match repo_access::may_write(&state, &repo_model, Some(user_id)).await {
        Ok(allowed) => allowed,
        Err(e) => return e.into_response(),
    };
    let touches_management_fields = req.labels.is_some()
        || req.assignee_id.is_some()
        || req.assignee.is_some()
        || req.milestone_id.is_some();

    if !can_write && (existing.author_id != user_id || touches_management_fields) {
        return AppError::forbidden("write access required").into_response();
    }

    if let Some(Some(milestone_id)) = req.milestone_id {
        if let Err(e) = milestone_in_repo(&state, repo_model.id, milestone_id).await {
            return e.into_response();
        }
    }

    let assignee_id = match resolve_requested_assignee(
        &state,
        &repo_model,
        req.assignee_id,
        req.assignee,
    )
    .await
    {
        Ok(assignee_id) => assignee_id,
        Err(e) => return e.into_response(),
    };

    match rg_core::issue::update_issue(
        &state.db_pools(),
        repo_model.id,
        number,
        req.title,
        req.body,
        req.state,
        req.labels,
        assignee_id,
        req.milestone_id,
        Some(user_id),
        Some(&state.agent_run_launcher()),
    )
    .await
    {
        Ok(issue) => {
            let issue = match issue_with_author(&state.db, issue).await {
                Ok(issue) => issue.linked(&crate::html_url::Links::new(&state, &owner, &repo)),
                Err(error) => return error.into_response(),
            };
            (StatusCode::OK, Json(issue)).into_response()
        }
        // An unknown issue is now the 404 the service reports, a rejected title
        // or state stays 400, and a failed update is finally a 5xx.
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Comment handlers ────────────────────────────────────────────────────

/// The page of an issue's comments to answer with. Neither given lists all of
/// them, as the issue page reads them; either given answers that one page,
/// `per_page` defaulting to 20 and capped at 100 (card_1e2bac67d891). A page
/// shorter than `per_page` is the last one.
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CommentPageQuery {
    /// Page number, from 1.
    pub page: Option<u64>,
    /// Comments per page (1-100, default 20).
    pub per_page: Option<u64>,
}

impl CommentPageQuery {
    /// `(offset, limit)` of the page asked for, when one was.
    fn page(&self) -> Option<(u64, u64)> {
        if self.page.is_none() && self.per_page.is_none() {
            return None;
        }
        let pagination = PaginationParams::new(
            self.page.unwrap_or_else(crate::pagination::default_page),
            self.per_page
                .unwrap_or_else(crate::pagination::default_per_page),
        );
        Some((pagination.offset(), pagination.limit()))
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues/{number}/comments",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
        CommentPageQuery,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_comments(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    headers: HeaderMap,
    Query(query): Query<CommentPageQuery>,
) -> impl IntoResponse {
    let reader = super::auth::extract_user_id(&headers, &state.jwt_secret);
    match rg_core::issue::list_comments(&state.db, repo_model.id, number, query.page()).await {
        Ok(comments) => {
            match comment_responses(
                &state,
                &owner,
                &repo,
                repo_model.id,
                Some(number),
                comments,
                reader,
            )
            .await
            {
                Ok(comments) => (StatusCode::OK, Json(comments)).into_response(),
                Err(error) => error.into_response(),
            }
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues/{number}/comments",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn add_comment(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(req): Json<CreateCommentRequest>,
) -> impl IntoResponse {
    match rg_core::issue::add_comment_with_agent(
        &state.db_pools(),
        repo_model.id,
        number,
        user_id,
        req.body,
        &state.agent_run_launcher(),
    )
    .await
    {
        Ok(comment) => {
            match comment_response(
                &state,
                &owner,
                &repo,
                repo_model.id,
                Some(number),
                comment,
                user_id,
            )
            .await
            {
                Ok(comment) => (StatusCode::CREATED, Json(comment)).into_response(),
                Err(error) => error.into_response(),
            }
        }
        // Empty body → 400 (typed in the service), unknown issue → 404, failed
        // insert → 5xx. All three used to be 400.
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// The assignee's username, resolved through the same per-response cache as
/// the author's — an unassigned issue asks nothing of the database.
async fn assignee_name(
    db: &sea_orm::DatabaseConnection,
    names: &mut super::author_names::AuthorNames,
    assignee_id: Option<i64>,
) -> Result<Option<String>, AppError> {
    match assignee_id {
        Some(assignee_id) => names.name(db, assignee_id).await,
        None => Ok(None),
    }
}

async fn issue_with_author(
    db: &sea_orm::DatabaseConnection,
    issue: rg_db::entities::issue::Model,
) -> Result<IssueResponse, AppError> {
    issues_with_authors(db, vec![issue])
        .await?
        .pop()
        .ok_or_else(|| AppError::internal("the issue row was lost on the way to its answer"))
}

/// The pull request that closed `issue`, if it is closed. A server of an earlier
/// version opens an issue and leaves this in its row.
fn closing_pull(issue: &rg_db::entities::issue::Model) -> Option<i64> {
    issue.closed_by_pull_id.filter(|_| issue.state == "closed")
}

async fn issues_with_authors(
    db: &sea_orm::DatabaseConnection,
    issues: Vec<rg_db::entities::issue::Model>,
) -> Result<Vec<IssueResponse>, AppError> {
    let mut names = super::author_names::AuthorNames::default();
    let mut responses = Vec::with_capacity(issues.len());
    names
        .prefetch(
            db,
            issues
                .iter()
                .flat_map(|issue| std::iter::once(issue.author_id).chain(issue.assignee_id)),
        )
        .await?;
    let mut closed_by: Vec<i64> = issues.iter().filter_map(closing_pull).collect();
    closed_by.sort_unstable();
    closed_by.dedup();
    let pull_numbers = rg_db::ops::pull_request_ops::numbers_by_ids(db, &closed_by)
        .await
        .map_err(AppError::from)?;
    let issues = rg_core::issue::issues_with_labels(db, issues)
        .await
        .map_err(AppError::from)?;
    for issue in issues {
        let (author, author_bot_owner) = names.author(db, issue.issue.author_id).await?;
        let assignee = assignee_name(db, &mut names, issue.issue.assignee_id).await?;
        let closed_by_pull_number = closing_pull(&issue.issue)
            .and_then(|pull| pull_numbers.get(&(issue.issue.repo_id, pull)).copied());
        responses.push(IssueResponse {
            issue,
            author,
            author_bot_owner,
            assignee,
            original_assignees: Vec::new(),
            closed_by_pull_number,
            html_url: None,
            author_can_write: None,
        });
    }
    Ok(responses)
}

/// `comments` as every answer that carries them shows them: with their authors,
/// their links, the files uploaded into them and the reactions to them, `reader`
/// being told their own. What it asks of the database does not grow with the
/// number of comments.
async fn comment_responses(
    state: &AppState,
    owner: &str,
    repo_name: &str,
    repo_id: i64,
    issue_number: Option<i64>,
    comments: Vec<rg_db::entities::issue_comment::Model>,
    reader: Option<i64>,
) -> Result<Vec<CommentResponse>, AppError> {
    let ids: Vec<i64> = comments.iter().map(|comment| comment.id).collect();
    let mut attachments = super::attachments::of_comments(
        &state.db,
        owner,
        repo_name,
        repo_id,
        CommentKind::Issue,
        &ids,
    )
    .await?;
    let mut reactions =
        super::reactions::of_comments(&state.db, CommentKind::Issue, &ids, reader).await?;
    let links = crate::html_url::Links::new(state, owner, repo_name);
    Ok(comments_with_authors(&state.db, comments)
        .await?
        .into_iter()
        .map(|mut response| {
            let id = response.comment.id;
            response.attachments = attachments.remove(&id).unwrap_or_default();
            response.reactions = reactions.remove(&id).unwrap_or_default();
            match issue_number {
                Some(number) => response.linked(&links, number),
                None => response,
            }
        })
        .collect())
}

/// One comment; see [`comment_responses`].
async fn comment_response(
    state: &AppState,
    owner: &str,
    repo_name: &str,
    repo_id: i64,
    issue_number: Option<i64>,
    comment: rg_db::entities::issue_comment::Model,
    actor_id: i64,
) -> Result<CommentResponse, AppError> {
    comment_responses(
        state,
        owner,
        repo_name,
        repo_id,
        issue_number,
        vec![comment],
        Some(actor_id),
    )
    .await?
    .pop()
    .ok_or_else(|| AppError::internal("a comment was lost on the way to its answer"))
}

async fn comments_with_authors(
    db: &sea_orm::DatabaseConnection,
    comments: Vec<rg_db::entities::issue_comment::Model>,
) -> Result<Vec<CommentResponse>, AppError> {
    let mut names = super::author_names::AuthorNames::default();
    names
        .prefetch(db, comments.iter().map(|comment| comment.author_id))
        .await?;
    let mut responses = Vec::with_capacity(comments.len());
    for comment in comments {
        let (author, author_bot_owner) = names.author(db, comment.author_id).await?;
        responses.push(CommentResponse {
            comment,
            author,
            author_bot_owner,
            html_url: None,
            attachments: Vec::new(),
            reactions: Vec::new(),
        });
    }
    Ok(responses)
}

// ── Milestone handlers ──────────────────────────────────────────────────

/// A milestone together with its combined open/closed item counts (issues and
/// pull requests together, matching GitHub).
#[derive(Serialize)]
pub struct MilestoneResponse {
    #[serde(flatten)]
    pub milestone: rg_db::entities::milestone::Model,
    pub open_issues: i64,
    pub closed_issues: i64,
}

impl MilestoneResponse {
    fn with_counts(
        milestone: rg_db::entities::milestone::Model,
        counts: rg_db::ops::milestone_ops::MilestoneCounts,
    ) -> Self {
        Self {
            milestone,
            open_issues: counts.open_issues,
            closed_issues: counts.closed_issues,
        }
    }
}

async fn milestones_with_counts(
    db: &sea_orm::DatabaseConnection,
    repo_id: i64,
    milestones: Vec<rg_db::entities::milestone::Model>,
) -> Result<Vec<MilestoneResponse>, AppError> {
    let ids: Vec<i64> = milestones.iter().map(|m| m.id).collect();
    let counts = rg_db::ops::milestone_ops::counts_by_milestone_ids(db, repo_id, &ids)
        .await
        .map_err(AppError::from)?;
    Ok(milestones
        .into_iter()
        .map(|m| {
            let c = counts.get(&m.id).copied().unwrap_or_default();
            MilestoneResponse::with_counts(m, c)
        })
        .collect())
}

async fn milestone_with_counts(
    db: &sea_orm::DatabaseConnection,
    repo_id: i64,
    milestone: rg_db::entities::milestone::Model,
) -> Result<MilestoneResponse, AppError> {
    let counts = rg_db::ops::milestone_ops::counts_by_milestone_ids(db, repo_id, &[milestone.id])
        .await
        .map_err(AppError::from)?;
    let c = counts.get(&milestone.id).copied().unwrap_or_default();
    Ok(MilestoneResponse::with_counts(milestone, c))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListMilestonesQuery {
    /// `open`, `closed`, or `all`. Absent lists every milestone; anything else
    /// is a `400` (card_8d29eeb02ee1).
    #[param(schema_with = crate::api::list_state::milestone_states)]
    pub state: Option<String>,
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/milestones",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ListMilestonesQuery,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_milestones(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    Path((_, _)): Path<(String, String)>,
    Query(params): Query<ListMilestonesQuery>,
) -> impl IntoResponse {
    // The write side already refuses a state the listing cannot filter on
    // (card_09b2665584ed); the read side answered `200 []` to the same typo.
    let state_filter = match rg_core::list_state::parse_or(
        params.state.as_deref(),
        rg_core::list_state::ALL,
        &rg_core::list_state::MILESTONE_STATES,
    ) {
        Ok(state) => state,
        Err(error) => return AppError::from(error).into_response(),
    };
    match rg_db::ops::milestone_ops::list_by_repo(&state.db, repo.id, state_filter).await {
        Ok(milestones) => match milestones_with_counts(&state.db, repo.id, milestones).await {
            Ok(milestones) => (StatusCode::OK, Json(milestones)).into_response(),
            Err(e) => e.into_response(),
        },
        Err(e) => AppError::from(e).into_response(),
    }
}

#[derive(Deserialize)]
pub struct CreateMilestoneRequest {
    pub title: String,
    pub description: Option<String>,
    pub due_date: Option<String>,
    pub state: Option<String>,
}

fn parse_milestone_due_date(
    value: Option<&str>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AppError> {
    value
        .map(|value| crate::instants::parse("due_date", value))
        .transpose()
}

/// A milestone's title is a one-line field (`VARCHAR(255)` on MySQL); its
/// description is a body.
fn check_milestone_lengths(title: Option<&str>, description: Option<&str>) -> anyhow::Result<()> {
    use rg_core::text_limits::{check_optional, MAX_BODY_CHARS, MAX_LINE_CHARS};
    check_optional("title", title, MAX_LINE_CHARS)?;
    check_optional("description", description, MAX_BODY_CHARS)
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/milestones",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn create_milestone(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoWrite { repo, .. }: RepoWrite,
    Json(body): Json<CreateMilestoneRequest>,
) -> impl IntoResponse {
    let now = chrono::Utc::now();
    // A state the listing cannot filter on makes the milestone unreachable:
    // `list_by_repo` compares `state` for equality, so `clsoed` answered `201`
    // and produced a row that shows up under neither tab (card_09b2665584ed).
    let milestone_state = match body.state.as_deref() {
        None => rg_core::issue::MilestoneState::Open,
        Some(state) => match rg_core::issue::MilestoneState::parse(state) {
            Ok(state) => state,
            Err(error) => return AppError::from(error).into_response(),
        },
    };
    let due_date = match parse_milestone_due_date(body.due_date.as_deref()) {
        Ok(due_date) => due_date,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = check_milestone_lengths(Some(&body.title), body.description.as_deref()) {
        return AppError::from(error).into_response();
    }
    let model = rg_db::entities::milestone::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: sea_orm::Set(repo.id),
        title: sea_orm::Set(body.title),
        description: sea_orm::Set(body.description),
        state: sea_orm::Set(milestone_state.as_str().to_string()),
        due_date: sea_orm::Set(due_date.map(Into::into)),
        created_at: sea_orm::Set(now),
        updated_at: sea_orm::Set(now),
    };
    match rg_db::ops::milestone_ops::create(&state.db, model).await {
        Ok(m) => (
            StatusCode::CREATED,
            Json(MilestoneResponse::with_counts(m, Default::default())),
        )
            .into_response(),
        // Nothing about this call can fail on the caller's account — the request
        // was fully validated above and this is a plain insert. `bad_request`
        // here turned a dead connection pool into "your milestone is malformed".
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/milestones/{id}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_milestone(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    // The access check above is about `owner/name`, so the milestone it guards
    // has to be the one that lives there. Without this, the route reads any
    // milestone id through whatever repo the caller can open.
    match milestone_in_repo(&state, repo.id, id).await {
        Ok(m) => match milestone_with_counts(&state.db, repo.id, m).await {
            Ok(milestone) => (StatusCode::OK, Json(milestone)).into_response(),
            Err(e) => e.into_response(),
        },
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
pub struct UpdateMilestoneRequest {
    pub title: Option<String>,
    // `null` clears the field; an absent key leaves it alone. See
    // `crate::api::clearable` for why the attribute is load-bearing.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub description: Option<Option<String>>,
    pub state: Option<String>,
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub due_date: Option<Option<String>>,
}

#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/milestones/{id}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn update_milestone(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    Json(body): Json<UpdateMilestoneRequest>,
) -> impl IntoResponse {
    // The write check the extractor ran was about `owner/name`, so the milestone it guards
    // has to be the one that lives there — matching `get_milestone`. Without the
    // `repo_id` comparison, write access to a single repository was enough to
    // edit the milestones of every other one, and a 403 on the mismatch would
    // still confirm that the id exists.
    let existing = match milestone_in_repo(&state, repo.id, id).await {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    match update_milestone_after_read(&state.db, existing, body, || std::future::ready(Ok(())))
        .await
    {
        Ok(updated) => {
            let milestone = updated.milestone;
            if updated.state_changed
                && milestone.state == rg_core::issue::MilestoneState::Closed.as_str()
            {
                if let Err(e) = rg_core::issue::notify_milestone_closed(
                    &state.db_pools(),
                    repo.id,
                    milestone.id,
                    Some(actor_id),
                    Some(&state.delivery_tracker),
                )
                .await
                {
                    tracing::warn!(milestone_id = %milestone.id, error = %format!("{e:#}"), "failed to announce the closed milestone");
                }
            }
            match milestone_with_counts(&state.db, repo.id, milestone).await {
                Ok(milestone) => (StatusCode::OK, Json(milestone)).into_response(),
                Err(e) => e.into_response(),
            }
        }
        Err(e) => e.into_response(),
    }
}

/// Testable boundary between the repository-scoped read and the conditional
/// milestone write.
async fn update_milestone_after_read<F, Fut>(
    db: &sea_orm::DatabaseConnection,
    existing: rg_db::entities::milestone::Model,
    body: UpdateMilestoneRequest,
    after_read: F,
) -> Result<rg_db::ops::milestone_ops::MilestoneUpdate, AppError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), AppError>>,
{
    let state = match body.state {
        Some(state) => {
            // There used to be no `else` here: an unrecognised state was
            // dropped on the floor and the response carried the milestone in
            // its old state under a `200 OK` (card_09b2665584ed).
            Some(
                rg_core::issue::MilestoneState::parse(&state)
                    .map_err(AppError::from)?
                    .as_str()
                    .to_string(),
            )
        }
        None => None,
    };
    let due_date = body
        .due_date
        .map(|date| parse_milestone_due_date(date.as_deref()))
        .transpose()?;
    check_milestone_lengths(
        body.title.as_deref(),
        body.description.as_ref().and_then(Option::as_deref),
    )
    .map_err(AppError::from)?;

    after_read().await?;

    rg_db::ops::milestone_ops::update(
        db,
        existing.id,
        body.title,
        body.description,
        state,
        due_date,
        chrono::Utc::now(),
    )
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| AppError::not_found("milestone not found".to_string()))
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/milestones/{id}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "No such milestone, or it belongs to another repository",
         body = serde_json::Value),
    ),
)]
pub async fn delete_milestone(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoWrite { repo, .. }: RepoWrite,
) -> impl IntoResponse {
    // `delete_by_id` deletes whatever row carries that id, so the milestone has
    // to be read and matched against the repository whose write access was
    // checked first — otherwise write access to one repository deleted the
    // milestones of any other, silently and without even a lookup.
    if let Err(e) = milestone_in_repo(&state, repo.id, id).await {
        return e.into_response();
    }
    // That lookup and this `DELETE` are two statements, so a concurrent delete
    // can land in between; the 204 therefore comes from `rows_affected` rather
    // than from the row having existed a moment ago.
    match rg_db::ops::milestone_ops::delete_by_id(&state.db, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => AppError::not_found("milestone not found").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Issue Labels handlers ───────────────────────────────────────────────

/// GET /api/v1/repos/:owner/:name/issues/:number/labels
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues/{number}/labels",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_issue_labels(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    // Same gate as `get_issue` / `list_comments`: the labels of an issue are as
    // private as the issue itself, and without `HeaderMap` this handler could
    // not tell an anonymous caller from the owner at all.

    match rg_core::issue::get_issue(&state.db, repo.id, number).await {
        Ok(issue) => match rg_core::label::service::get_issue_labels(&state.db, issue.id).await {
            Ok(labels) => (StatusCode::OK, Json(serde_json::json!(labels))).into_response(),
            Err(e) => AppError::from(e).into_response(),
        },
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Request body for editing a comment.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct EditCommentRequest {
    pub body: String,
}

/// The caller as a comment moderator: who they are, and whether they
/// administer the repository the comment lives in.
pub(crate) async fn comment_moderator(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    actor_id: i64,
) -> Result<rg_core::issue::moderation::Moderator, AppError> {
    Ok(rg_core::issue::moderation::Moderator {
        actor_id,
        administers: repo_access::administers(state, repo, actor_id).await?,
    })
}

/// Edit an issue comment — its author, or a repository administrator
/// (card_60961272e1ba).
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("comment_id" = i64, Path, description = "comment id"),
    ),
    request_body = EditCommentRequest,
    responses(
        (status = 200, description = "Edited", body = serde_json::Value),
        (status = 400, description = "Empty body", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Neither its author nor an administrator", body = serde_json::Value),
        (status = 404, description = "No such comment in this repository", body = serde_json::Value),
    ),
)]
pub async fn edit_comment(
    State(state): State<AppState>,
    Path((owner, name, comment_id)): Path<(String, String, i64)>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Json(req): Json<EditCommentRequest>,
) -> impl IntoResponse {
    let moderator = match comment_moderator(&state, &repo, actor_id).await {
        Ok(moderator) => moderator,
        Err(e) => return e.into_response(),
    };
    match rg_core::issue::moderation::edit_issue_comment(
        &state.db, repo.id, comment_id, moderator, &req.body,
    )
    .await
    {
        // The same shape `POST …/comments` and the comment list answer with —
        // the row flattened, its author and its `html_url` — so a client that
        // edits a comment can show the link it was just given on creation
        // (card_fffb0abdbf40). The row is a superset of the old answer.
        Ok(comment) => {
            let issue_number =
                match rg_db::ops::issue_ops::find_by_id(&state.db, comment.issue_id).await {
                    Ok(issue) => issue.map(|issue| issue.number),
                    Err(error) => return AppError::from(error).into_response(),
                };
            match comment_response(
                &state,
                &owner,
                &name,
                repo.id,
                issue_number,
                comment,
                actor_id,
            )
            .await
            {
                Ok(comment) => (StatusCode::OK, Json(comment)).into_response(),
                Err(error) => error.into_response(),
            }
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Delete an issue comment and its attachments — its author, or a repository
/// administrator (card_60961272e1ba).
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("comment_id" = i64, Path, description = "comment id"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Neither its author nor an administrator", body = serde_json::Value),
        (status = 404, description = "No such comment in this repository", body = serde_json::Value),
    ),
)]
pub async fn delete_comment(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((owner, name, comment_id)): Path<(String, String, i64)>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
) -> impl IntoResponse {
    let moderator = match comment_moderator(&state, &repo, actor_id).await {
        Ok(moderator) => moderator,
        Err(e) => return e.into_response(),
    };
    match rg_core::issue::moderation::delete_issue_comment(
        &state.db,
        state.blob_storage.as_ref(),
        repo.id,
        comment_id,
        moderator,
    )
    .await
    {
        Ok(comment) => {
            let actor =
                rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, actor_id).await;
            rg_core::audit::record(
                &state.db,
                &actor,
                "issue_comment.delete",
                Some("issue_comment"),
                Some(comment.id),
                Some(&format!("{owner}/{name}")),
                Some(&headers),
                Some(serde_json::json!({
                    "issue_id": comment.issue_id,
                    "author_id": comment.author_id,
                })),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Delete an issue with its comments, labels and attachments — repository
/// administrators only (card_60961272e1ba).
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/issues/{number}",
    tag = "Issues",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "issue number"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Not a repository administrator", body = serde_json::Value),
        (status = 404, description = "No such issue", body = serde_json::Value),
    ),
)]
pub async fn delete_issue(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((owner, name, number)): Path<(String, String, i64)>,
    repo_access::RepoAdmin { repo, actor_id }: repo_access::RepoAdmin,
) -> impl IntoResponse {
    match rg_core::issue::moderation::delete_issue(
        &state.db,
        state.blob_storage.as_ref(),
        repo.id,
        number,
        actor_id,
    )
    .await
    {
        Ok(issue) => {
            let actor =
                rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, actor_id).await;
            rg_core::audit::record(
                &state.db,
                &actor,
                "issue.delete",
                Some("issue"),
                Some(issue.id),
                Some(&format!("{owner}/{name}#{number}")),
                Some(&headers),
                Some(serde_json::json!({ "title": issue.title, "author_id": issue.author_id })),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[cfg(test)]
mod author_enrichment_tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database};

    async fn test_db() -> sea_orm::DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.expect("connect test DB");
        rg_db::run_migrations(&db)
            .await
            .expect("run test migrations");
        db
    }

    fn issue(author_id: i64) -> rg_db::entities::issue::Model {
        let now = Utc::now();
        rg_db::entities::issue::Model {
            id: 1,
            repo_id: 1,
            number: 1,
            title: "enrichment boundary".to_string(),
            body: None,
            state: "open".to_string(),
            author_id,
            assignee_id: None,
            milestone_id: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            deleted_at: None,
            original_author: None,
            original_author_id: None,
            original_service: None,
            closed_by_pull_id: None,
        }
    }

    fn comment(id: i64, author_id: i64) -> rg_db::entities::issue_comment::Model {
        let now = Utc::now();
        rg_db::entities::issue_comment::Model {
            id,
            issue_id: 1,
            author_id,
            body: format!("comment {id}"),
            created_at: now,
            updated_at: now,
            original_author: None,
            original_author_id: None,
            original_service: None,
        }
    }

    #[tokio::test]
    async fn author_enrichment_keeps_existing_and_genuinely_missing_users_distinct() {
        let db = test_db().await;
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "enrichment-author",
            "enrichment-author@example.com",
            "irrelevant-in-this-test",
            "",
        )
        .await
        .expect("create author");

        let enriched = issue_with_author(&db, issue(user.id))
            .await
            .expect("existing author lookup");
        assert_eq!(enriched.author.as_deref(), Some("enrichment-author"));
        assert_eq!(enriched.issue.labels, None);

        let enriched = comments_with_authors(&db, vec![comment(1, i64::MAX)])
            .await
            .expect("missing author is a valid result");
        assert_eq!(enriched[0].author, None);
    }

    /// How many statements `issues_with_authors` sends for a page whose
    /// issues are written and assigned by `authors` distinct people, one of
    /// them a bot whose owner has to be named too.
    async fn statements_for_a_page_by(authors: usize) -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let mut db = test_db().await;
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "page-bot-owner",
            "page-bot-owner@example.com",
            "irrelevant-in-this-test",
            "",
        )
        .await
        .expect("create bot owner");
        let mut people = Vec::new();
        for index in 0..authors {
            let user = rg_db::ops::user_ops::create_user(
                &db,
                &format!("page-author-{index}"),
                &format!("page-author-{index}@example.com"),
                "irrelevant-in-this-test",
                "",
            )
            .await
            .expect("create author");
            people.push(user.id);
        }
        db.execute_unprepared(&format!(
            "UPDATE users SET bot_owner_id = {} WHERE id = {}",
            owner.id, people[0]
        ))
        .await
        .expect("make the first author a bot");

        let page: Vec<_> = (0..20)
            .map(|position| {
                let mut row = issue(people[position % authors]);
                row.id = position as i64 + 1;
                row.number = position as i64 + 1;
                row.assignee_id = Some(people[(position + 1) % authors]);
                row
            })
            .collect();

        let statements = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&statements);
        db.set_metric_callback(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let enriched = issues_with_authors(&db, page)
            .await
            .expect("enrich the page");
        assert_eq!(enriched.len(), 20);
        assert_eq!(
            enriched[0].author_bot_owner.as_deref(),
            Some("page-bot-owner"),
            "the bot's owner is named"
        );
        assert!(enriched
            .iter()
            .all(|row| row.author.is_some() && row.assignee.is_some()));
        statements.load(Ordering::SeqCst)
    }

    /// card_f25c98fdf3ee: listing issues used to ask for each author (and each
    /// assignee, and each bot's owner) separately, so a page by twenty people
    /// cost twenty-odd extra queries. The page now costs the same however many
    /// people wrote it.
    #[tokio::test]
    async fn a_page_of_issues_costs_the_same_queries_whoever_wrote_it() {
        let by_one = statements_for_a_page_by(1).await;
        let by_twenty = statements_for_a_page_by(20).await;
        assert_eq!(
            by_one, by_twenty,
            "statements for a page by 1 author ({by_one}) and by 20 authors ({by_twenty}) differ"
        );
        assert!(by_twenty <= 4, "a page took {by_twenty} statements");
    }

    #[tokio::test]
    async fn author_enrichment_propagates_a_broken_users_table_for_single_and_list_paths() {
        let db = test_db().await;
        db.execute_unprepared("DROP TABLE users")
            .await
            .expect("break author lookup after loading the primary models");

        let single = issue_with_author(&db, issue(1)).await;
        assert!(
            single
                .err()
                .is_some_and(|error| error.status().is_server_error()),
            "single-item enrichment must fail with 5xx when the user lookup fails"
        );

        let list = comments_with_authors(&db, vec![comment(1, 1), comment(2, 1)]).await;
        assert!(
            list.err()
                .is_some_and(|error| error.status().is_server_error()),
            "list enrichment must fail with 5xx when the user lookup fails"
        );
    }
}

#[cfg(test)]
mod milestone_update_delete_tests {
    use super::*;
    use sea_orm::{NotSet, Set};

    async fn fixture() -> (
        tempfile::TempDir,
        sea_orm::DatabaseConnection,
        rg_db::entities::milestone::Model,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "milestone-race-owner",
            "milestone-race-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("milestone-race-repo".to_string()),
                description: Set(None),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .expect("create repository");
        let milestone = rg_db::ops::milestone_ops::create(
            &db,
            rg_db::entities::milestone::ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                title: Set("One".to_string()),
                description: Set(None),
                state: Set("open".to_string()),
                due_date: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create milestone");

        (dir, db, milestone)
    }

    #[tokio::test]
    async fn delete_after_the_scoped_read_is_http_not_found() {
        let (_dir, db, milestone) = fixture().await;
        let milestone_id = milestone.id;

        let error = update_milestone_after_read(
            &db,
            milestone,
            UpdateMilestoneRequest {
                title: Some("Too late".to_string()),
                description: None,
                state: Some("closed".to_string()),
                due_date: None,
            },
            || async {
                assert!(rg_db::ops::milestone_ops::delete_by_id(&db, milestone_id)
                    .await
                    .map_err(AppError::from)?);
                Ok(())
            },
        )
        .await
        .expect_err("a winning delete must not become a successful milestone update");

        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
mod label_filter_tests {
    use super::label_filter;

    fn pairs(raw: &[(&str, &str)]) -> Vec<(String, String)> {
        raw.iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// The whole point of the repeated key: a comma inside the name stays
    /// inside the name.
    #[test]
    fn a_repeated_key_carries_a_comma_as_part_of_the_name() {
        assert_eq!(
            label_filter(&pairs(&[("label", "release, urgent")]), None),
            vec!["release, urgent".to_string()],
        );
    }

    /// Two names asked for structurally stay two names — the AND is not lost
    /// along with the split.
    #[test]
    fn two_repeated_keys_stay_two_names() {
        assert_eq!(
            label_filter(&pairs(&[("label", "bug"), ("label", "urgent")]), None),
            vec!["bug".to_string(), "urgent".to_string()],
        );
    }

    /// A client that knows the unambiguous spelling is not also asking the
    /// ambiguous question.
    #[test]
    fn the_repeated_key_wins_over_the_legacy_string() {
        assert_eq!(
            label_filter(&pairs(&[("label", "release, urgent")]), Some("bug,urgent")),
            vec!["release, urgent".to_string()],
        );
    }

    /// Nothing about the old spelling changes for the clients still using it.
    #[test]
    fn the_legacy_string_still_splits_and_trims() {
        assert_eq!(
            label_filter(&[], Some(" bug , urgent ,, ")),
            vec!["bug".to_string(), "urgent".to_string()],
        );
    }

    /// `?label=` names no label this instance can hold, so it filters nothing
    /// rather than asking for an empty name.
    #[test]
    fn an_empty_repeated_key_is_not_a_filter() {
        assert!(label_filter(&pairs(&[("label", "")]), None).is_empty());
        assert!(label_filter(&[], Some("")).is_empty());
        assert!(label_filter(&[], None).is_empty());
    }

    /// Outer whitespace is part of the name `create_label` stored, and only the
    /// verbatim repeated value can address it.
    #[test]
    fn the_repeated_key_keeps_outer_whitespace() {
        assert_eq!(
            label_filter(&pairs(&[("label", " bug ")]), None),
            vec![" bug ".to_string()],
        );
    }

    /// Other query keys are not label names.
    #[test]
    fn unrelated_keys_are_ignored() {
        assert_eq!(
            label_filter(
                &pairs(&[("state", "open"), ("label", "bug"), ("per_page", "10")]),
                None,
            ),
            vec!["bug".to_string()],
        );
    }
}
