//! Issue service — business logic for Issue CRUD, labels, milestones, comments.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, Set,
    TransactionTrait,
};

use crate::db::DbPools;
use crate::db_retry::{classify, classify_anyhow};
use crate::repo::service::{lock_repo_and_require_write, RepoOrgChanged};
use rg_db::entities::issue::{self, Model as Issue};
use rg_db::entities::issue_comment::{self, Model as Comment};
use rg_db::ops::{issue_comment_ops, issue_label_ops, issue_ops};

#[cfg(test)]
type IssueTestHook = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

#[cfg(test)]
tokio::task_local! {
    static BEFORE_ISSUE_CREATE_TX_HOOK: IssueTestHook;
    static BEFORE_ISSUE_UPDATE_TX_HOOK: IssueTestHook;
    static AFTER_ISSUE_UPDATE_COMMIT_HOOK: IssueTestHook;
}

#[cfg(test)]
async fn run_before_issue_create_tx_hook() {
    let hook = BEFORE_ISSUE_CREATE_TX_HOOK
        .try_with(std::sync::Arc::clone)
        .ok();
    if let Some(hook) = hook {
        hook().await;
    }
}

#[cfg(test)]
async fn run_before_issue_update_tx_hook() {
    let hook = BEFORE_ISSUE_UPDATE_TX_HOOK
        .try_with(std::sync::Arc::clone)
        .ok();
    if let Some(hook) = hook {
        hook().await;
    }
}

#[cfg(test)]
async fn run_after_issue_update_commit_hook() {
    let hook = AFTER_ISSUE_UPDATE_COMMIT_HOOK
        .try_with(std::sync::Arc::clone)
        .ok();
    if let Some(hook) = hook {
        hook().await;
    }
}

#[derive(Clone, Copy, Debug)]
struct AgentRunIssueCreator {
    run_id: i64,
    attempt_id: i64,
    bot_id: i64,
}

enum CreateLabels<'a> {
    None,
    User(&'a [String]),
    Template(&'a [String]),
    #[cfg(test)]
    PreResolved(Vec<i64>),
}

// ── Milestone state ─────────────────────────────────────────────────────

/// The two positions of `milestones.state`.
///
/// The column is a free-form string that three writers filled in and one reader
/// filters on with exact equality, and the domain was written down only in a
/// doc comment on the entity. So `POST /milestones {"state":"clsoed"}` answered
/// `201 Created` and produced a milestone that appears in neither
/// `?state=open` nor `?state=closed` — it exists and cannot be reached — while
/// `PATCH` compared the value, silently dropped anything else, and answered
/// `200 OK` with the milestone unchanged (card_09b2665584ed).
///
/// Both doors parse through here now; the importers, which translate a foreign
/// vocabulary (`active` on GitLab) and legitimately fall back rather than fail,
/// name their result through [`MilestoneState::as_str`] instead of a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MilestoneState {
    Open,
    Closed,
}

impl MilestoneState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    /// Parse a state a client asked for. The error is
    /// [`crate::error::invalid_request`] — the one type `AppError::from` turns
    /// into a `400` — and states the rule without echoing the input.
    pub fn parse(state: &str) -> Result<Self> {
        match state {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            _ => Err(crate::error::invalid_request(
                "invalid milestone state: expected one of open, closed",
            )),
        }
    }
}

// ── Issue CRUD ──────────────────────────────────────────────────────────

/// Public issue view: the row itself plus label names read from their one
/// normalized owner (`issue_labels` → `labels`).
///
/// `labels` intentionally keeps the historic JSON-string wire shape. The web
/// client already normalizes that string to an array, and removing the storage
/// duplicate is not permission to break API consumers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IssueWithLabels {
    #[serde(flatten)]
    pub issue: Issue,
    pub labels: Option<String>,
}

fn serialize_label_names(names: Vec<String>) -> Result<Option<String>> {
    if names.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(&names)
        .map(Some)
        .context("serialize canonical issue label names")
}

pub async fn issues_with_labels(
    db: &DatabaseConnection,
    issues: Vec<Issue>,
) -> Result<Vec<IssueWithLabels>> {
    let issue_ids = issues.iter().map(|issue| issue.id).collect::<Vec<_>>();
    let mut names_by_issue = issue_label_ops::get_label_names_by_issue_ids(db, &issue_ids).await?;
    issues
        .into_iter()
        .map(|issue| {
            let names = names_by_issue.remove(&issue.id).unwrap_or_default();
            Ok(IssueWithLabels {
                issue,
                labels: serialize_label_names(names)?,
            })
        })
        .collect()
}

/// Create a new issue in the given repo, optionally assigning it on the way in.
///
/// `agent_runs` is how an assignment to a bot starts an agent run
/// ([`crate::agent::run`]), matching [`update_issue`]; `None` for a caller with
/// no CI wiring.
#[allow(clippy::too_many_arguments)]
pub async fn create_issue(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    author_id: i64,
    title: String,
    body: Option<String>,
    labels: Option<Vec<String>>,
    milestone_id: Option<i64>,
    assignee_id: Option<i64>,
    agent_runs: Option<&crate::agent::run::AgentRunLauncher<'_>>,
) -> Result<Issue> {
    create_issue_inner(
        db,
        repo_id,
        author_id,
        title,
        body,
        labels,
        true,
        milestone_id,
        assignee_id,
        agent_runs,
    )
    .await
}

/// [`create_issue`] when `labels` were read by the server from a repository
/// issue template rather than chosen by the reporter: template labels belong
/// to the repository's default branch and therefore do not require write
/// access from the reporter (`milestone_id` and `assignee_id` still do).
#[allow(clippy::too_many_arguments)]
pub async fn create_issue_with_template_labels(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    author_id: i64,
    title: String,
    body: Option<String>,
    template_labels: Vec<String>,
    milestone_id: Option<i64>,
    assignee_id: Option<i64>,
    agent_runs: Option<&crate::agent::run::AgentRunLauncher<'_>>,
) -> Result<Issue> {
    create_issue_inner(
        db,
        repo_id,
        author_id,
        title,
        body,
        Some(template_labels),
        false,
        milestone_id,
        assignee_id,
        agent_runs,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn create_issue_inner(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    author_id: i64,
    title: String,
    body: Option<String>,
    labels: Option<Vec<String>>,
    require_write_for_labels: bool,
    milestone_id: Option<i64>,
    assignee_id: Option<i64>,
    agent_runs: Option<&crate::agent::run::AgentRunLauncher<'_>>,
) -> Result<Issue> {
    let pools = db.owned();
    let db = pools.read();
    // `InvalidRequest`, not a bare `bail!`: this is the one outcome here the
    // caller *did* cause, and it is the only one allowed to become a 400. Every
    // other failure below is a query of ours and stays a 5xx.
    if title.trim().is_empty() {
        return Err(crate::error::invalid_request("issue title cannot be empty"));
    }
    crate::text_limits::check("title", &title, crate::text_limits::MAX_LINE_CHARS)?;
    crate::text_limits::check_optional(
        "body",
        body.as_deref(),
        crate::text_limits::MAX_BODY_CHARS,
    )?;

    let agent_run_creator = match crate::auth::credential_context::current()
        .and_then(|credential| credential.agent_run_attempt_id)
    {
        Some(attempt_id) => {
            if assignee_id.is_some() {
                return Err(crate::error::forbidden(
                    "an agent run cannot assign an issue",
                ));
            }
            let Some((attempt, run)) =
                rg_db::ops::agent_run_ops::find_attempt_and_run(db, attempt_id).await?
            else {
                return Err(crate::error::conflict("this agent run has ended"));
            };
            if run.active != Some(true) || attempt.finished_at.is_some() {
                return Err(crate::error::conflict("this agent run has ended"));
            }
            if run.repository_id != repo_id || run.bot_id != author_id {
                return Err(crate::error::forbidden(
                    "an agent run may create issues only in its own repository",
                ));
            }
            let latest = rg_db::ops::agent_run_ops::attempts_of_run(db, run.id)
                .await?
                .into_iter()
                .last();
            if !latest.is_some_and(|last| last.id == attempt_id && last.finished_at.is_none()) {
                return Err(crate::error::conflict("this agent run has ended"));
            }
            let Some(profile) = rg_db::ops::agent_profile_ops::find_by_bot(db, run.bot_id).await?
            else {
                return Err(crate::error::forbidden(
                    "this agent profile does not allow creating issues",
                ));
            };
            if !profile.enabled || !profile.can_create_issues {
                return Err(crate::error::forbidden(
                    "this agent profile does not allow creating issues",
                ));
            }
            if !rg_db::ops::agent_profile_ops::allows_repository(db, run.bot_id, repo_id).await? {
                return Err(crate::error::forbidden(
                    "this agent profile does not allow this repository",
                ));
            }
            Some(AgentRunIssueCreator {
                run_id: run.id,
                attempt_id,
                bot_id: run.bot_id,
            })
        }
        None => None,
    };

    // Resolved before anything is written: an unknown name is the caller's
    // mistake and must not leave a half-labelled issue behind. The junction is
    // the only stored owner; response views read the names back through it.
    if require_write_for_labels || agent_run_creator.is_some() {
        if let Some(names) = labels.as_deref() {
            crate::label::service::resolve_label_ids(db, repo_id, names).await?;
        }
    }

    // An issue created by an agent run never starts another agent run.
    let mut agent_plan = if agent_run_creator.is_some() {
        None
    } else {
        match (agent_runs, assignee_id) {
            (Some(launcher), Some(assignee)) => Some(
                crate::agent::run::plan_new_issue_assignment(
                    &pools,
                    launcher,
                    repo_id,
                    assignee,
                    Some(author_id),
                )
                .await,
            ),
            _ => None,
        }
    };
    let planned_run = match (&mut agent_plan, agent_runs) {
        (Some(crate::agent::run::NewIssuePlan::Start(plan)), Some(launcher)) => {
            Some((plan.as_mut(), launcher))
        }
        _ => None,
    };

    let now = Utc::now();
    let model = issue::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Allocated against the UNIQUE key by the insert below, not here: the
        // number is only free until someone else's insert takes it.
        number: sea_orm::NotSet,
        title: Set(title),
        body: Set(body),
        state: Set("open".to_string()),
        author_id: Set(author_id),
        assignee_id: Set(assignee_id),
        milestone_id: Set(milestone_id),
        created_at: Set(now),
        updated_at: Set(now),
        closed_at: Set(None),
        deleted_at: Set(None),
        original_author: sea_orm::NotSet,
        original_author_id: sea_orm::NotSet,
        original_service: sea_orm::NotSet,
        closed_by_pull_id: sea_orm::NotSet,
    };

    let create_labels = match (
        labels.as_deref(),
        require_write_for_labels || agent_run_creator.is_some(),
    ) {
        (None, _) => CreateLabels::None,
        (Some(names), true) => CreateLabels::User(names),
        (Some(names), false) => CreateLabels::Template(names),
    };
    let needs_write_check = (require_write_for_labels && labels.is_some())
        || milestone_id.is_some()
        || assignee_id.is_some()
        || agent_run_creator.is_some();

    #[cfg(test)]
    run_before_issue_create_tx_hook().await;

    // FTS sync is handled by database triggers created in the migration chain.
    let (issue, reservation) = insert_with_repo_number_gated(
        db,
        repo_id,
        needs_write_check.then_some(author_id),
        model,
        create_labels,
        planned_run,
        agent_run_creator,
        now,
        |_| std::future::ready(()),
    )
    .await?;
    count_opened(&issue);

    // Trigger issue.opened webhook
    let payload = serde_json::json!({
        "id": issue.id,
        "repo_id": issue.repo_id,
        "number": issue.number,
        "title": issue.title,
        "state": issue.state,
        "author_id": issue.author_id,
    });
    if let Err(e) =
        crate::webhook::service::trigger_issue_opened(&pools, repo_id, Some(author_id), &payload)
            .await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger issue.opened webhook");
    }

    if let Some(assignee) = issue.assignee_id {
        let assigned_payload = serde_json::json!({
            "event": "issue.assigned",
            "issue": {
                "id": issue.id,
                "number": issue.number,
                "title": issue.title,
            },
            "assignee_id": assignee,
        });
        if let Err(error) = crate::webhook::service::trigger_event(
            &pools,
            repo_id,
            "issue.assigned",
            Some(author_id),
            &assigned_payload,
        )
        .await
        {
            tracing::warn!(
                issue_id = issue.id,
                error = %format!("{error:#}"),
                "failed to trigger issue.assigned webhook"
            );
        }
        crate::notification::thread::spawn(
            &pools,
            crate::notification::thread::ThreadEvent::new(
                issue_subject(&issue),
                Some(author_id),
                "assigned this issue",
            )
            .to(assignee, crate::notification::thread::Reason::Assigned),
        );
    }

    // The author follows their issue; whoever the text mentions is told.
    // Watchers hear about every new issue, as they hear about pull requests.
    crate::notification::thread::spawn(
        &pools,
        crate::notification::thread::ThreadEvent::new(
            issue_subject(&issue),
            Some(author_id),
            "opened this issue",
        )
        .mentions_in(issue_text(&issue))
        .actor_subscribes("author"),
    );
    spawn_notify_watchers_issue_opened(&pools, &issue, author_id).await;

    if let (Some(launcher), Some(plan)) = (agent_runs, agent_plan) {
        crate::agent::run::launch(
            &pools,
            launcher,
            &issue,
            plan.into_assignment_plan(),
            reservation,
        )
        .await;
    }

    Ok(issue)
}

/// The issue as a notification subject.
fn issue_subject(issue: &Issue) -> crate::notification::thread::Subject {
    crate::notification::thread::Subject {
        kind: crate::notification::thread::SubjectKind::Issue,
        id: issue.id,
        number: issue.number,
        repo_id: issue.repo_id,
        title: issue.title.clone(),
    }
}

/// The text of an issue whose `@names` are mentions: its title and body.
fn issue_text(issue: &Issue) -> String {
    format!(
        "{}\n{}",
        issue.title,
        issue.body.as_deref().unwrap_or_default()
    )
}

/// Tell the repository's watchers that `issue` was opened.
async fn spawn_notify_watchers_issue_opened(
    db: &impl crate::db::DbPools,
    issue: &Issue,
    author_id: i64,
) {
    let read = db.read();
    let author_name = crate::notification::best_effort_user_by_id(
        read,
        author_id,
        issue.repo_id,
        "issue",
        "actor",
    )
    .await
    .map(|user| user.username)
    .unwrap_or_default();
    let body = if author_name.is_empty() {
        format!("Issue #{} opened: {}", issue.number, issue.title)
    } else {
        format!("{author_name} opened: {}", issue.title)
    };
    crate::notification::spawn_notify_watchers(
        db,
        crate::task_tracker::delivery_tracker(),
        crate::notification::WatchEvent {
            repo_id: issue.repo_id,
            author_name,
            title: format!("Issue #{} opened", issue.number),
            notification_type: "issue".to_string(),
            body: Some(body),
        },
    );
}

/// Insert one issue under a freshly allocated repository-local number, with its
/// canonical label rows in the same transaction.
///
/// [`issue_ops::next_number`] answers `MAX(number) + 1` in a statement of its
/// own, so two creates in the same repository can read the same answer and the
/// UNIQUE index on `(repo_id, number)` refuses the second insert. That
/// collision is a race this server opened between its own read and its own
/// write, not a malformed request: the loser re-reads the maximum and takes the
/// next free number instead of handing a correct caller a 500 to retry by hand.
///
/// Only the numbered insert is classified, and only a backend-confirmed UNIQUE
/// violation (plus the backend's own retryable-transaction outcomes) is
/// retried. A colliding label row, a foreign key, a check constraint or a dead
/// connection stays an error — otherwise the loop would spin on a failure that
/// re-reading cannot fix.
///
/// The two retryable outcomes are not retried the same way. A UNIQUE violation
/// means someone committed and `MAX(number) + 1` has moved, so the next attempt
/// starts immediately; a busy backend means nothing has moved yet, and
/// [`crate::db_retry`] makes that attempt wait — without which eight concurrent
/// creates on SQLite spend the whole attempt budget busy-spinning on a lock
/// that is still held and answer correct callers with a 5xx (card_f0fd0aaa87b5).
///
/// # Why the budget is a deadline and not an attempt count
///
/// The loop used to stop after thirty-two attempts. On SQLite this transaction
/// reads before it writes, so every one of those attempts is refused
/// *instantly* — about a third of a second in total, whatever is happening on
/// the database. Against another `POST .../issues` that is the right order of
/// magnitude. Against the code-index refresh, which holds SQLite's
/// database-wide writer lock for the whole publication of a repository
/// snapshot, it is not: the loser fails by construction rather than
/// occasionally, and a push into a large repository answered a correct caller
/// with a 5xx (card_d5612b049af6).
///
/// [`rg_db::contention::ContentionBudget::for_request_write`] replaces the
/// count with a deadline measured against how long a holder can plausibly
/// keep the lock, and short enough that the request behind it is still there.
/// The waits are still `rg_db::contention::contention_backoff`, so this loop
/// carries no backoff policy of its own.
///
/// `model.number` is set here; whatever the caller left in it is overwritten.
///
/// This is also where an issue is *counted* ([`count_opened`]), for the same
/// reason `repos_created_total` is counted in `create_repo_with_opts`. The
/// import, which writes an issue under the number it already has, counts it by
/// the same function. When only the REST handler counted, importing a
/// repository with four hundred issues moved `plombir_git_issues_opened_total`
/// by nothing.
///
/// An imported issue that arrives already closed is counted as closed too. The
/// alternative — counting the arrival but never its terminal state — makes
/// `issues_opened_total - issues_closed_total`, which is how an operator reads
/// the backlog off these two series, wrong by the whole imported history and
/// permanently so.
#[cfg(test)]
pub(crate) async fn insert_with_repo_number(
    db: &DatabaseConnection,
    repo_id: i64,
    model: issue::ActiveModel,
    label_ids: Option<Vec<i64>>,
) -> Result<Issue> {
    let labels = match label_ids {
        Some(ids) => CreateLabels::PreResolved(ids),
        None => CreateLabels::None,
    };
    let (issue, _) = insert_with_repo_number_gated(
        db,
        repo_id,
        None,
        model,
        labels,
        None,
        None,
        Utc::now(),
        |_| std::future::ready(()),
    )
    .await?;
    count_opened(&issue);
    Ok(issue)
}

/// Refuse to put an issue or a pull request into a milestone that was deleted
/// since the caller found it, and keep it from being deleted until `txn` has
/// committed.
pub(crate) async fn hold_milestone(
    txn: &DatabaseTransaction,
    milestone: Option<i64>,
) -> Result<()> {
    match milestone {
        Some(id) if !rg_db::ops::milestone_ops::hold(txn, id).await? => {
            Err(crate::error::not_found("milestone"))
        }
        _ => Ok(()),
    }
}

/// [`hold_milestone`], also verifying under lock that the milestone belongs to
/// `repo_id`.
async fn hold_milestone_in_repo(
    txn: &DatabaseTransaction,
    repo_id: i64,
    milestone: Option<i64>,
) -> Result<()> {
    match milestone {
        Some(id) if !rg_db::ops::milestone_ops::hold_in_repo(txn, repo_id, id).await? => {
            Err(crate::error::not_found("milestone"))
        }
        _ => Ok(()),
    }
}

/// Lock and verify the bot's live agent profile allows creating issues in
/// `repo_id`, returning its `max_issues_per_run` ceiling.
async fn lock_and_check_agent_create_profile(
    txn: &DatabaseTransaction,
    bot_id: i64,
    repo_id: i64,
) -> Result<i64> {
    let Some(profile) = rg_db::ops::agent_profile_ops::lock_by_bot(txn, bot_id).await? else {
        return Err(crate::error::forbidden(
            "this agent profile does not allow creating issues",
        ));
    };
    if !profile.enabled || !profile.can_create_issues {
        return Err(crate::error::forbidden(
            "this agent profile does not allow creating issues",
        ));
    }
    if !rg_db::ops::agent_profile_ops::profile_allows_repository_locked(txn, profile.id, repo_id)
        .await?
    {
        return Err(crate::error::forbidden(
            "this agent profile does not allow this repository",
        ));
    }
    Ok(profile.max_issues_per_run)
}

/// Insert one issue under exactly `number` — the number it had on the
/// platform it is imported from, so `Fixes #45` in the imported history still
/// closes the issue it closed there.
///
/// A number someone already holds is final, not a race to re-read past: the
/// insert fails with the UNIQUE violation ([`rg_db::is_unique_violation_anyhow`]
/// tells it apart) instead of taking another number, because a quietly moved
/// number sends every reference to the wrong issue.
///
/// One statement of the transaction the import writes the whole issue in. The
/// import retries that as a whole, and calls [`count_opened`] once it is
/// committed.
pub(crate) async fn insert_with_source_number(
    db: &impl ConnectionTrait,
    number: i64,
    mut model: issue::ActiveModel,
) -> Result<Issue> {
    model.number = Set(number);
    model.insert(db).await.map_err(|error| {
        let taken = rg_db::is_unique_violation(&error);
        let error = anyhow::Error::new(error).context("db: create issue");
        if taken {
            error.context(format!("issue #{number} already exists in this repository"))
        } else {
            error
        }
    })
}

/// Count an issue that was just created.
pub(crate) fn count_opened(issue: &Issue) {
    crate::metrics_hook::record_issue_opened();
    if issue.state == "closed" {
        crate::metrics_hook::record_issue_closed();
    }
}

/// The bounded allocate-then-insert loop behind [`insert_with_repo_number`].
///
/// `after_allocate` is a private test seam, called with the attempt number once
/// the number has been read but before it is written: production supplies a
/// ready future, while the regression test can hold two creates on the same
/// read without depending on scheduler timing.
#[allow(clippy::too_many_arguments)]
async fn insert_with_repo_number_gated<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    require_write_for: Option<i64>,
    model: issue::ActiveModel,
    labels: CreateLabels<'_>,
    mut planned_run: Option<(
        &mut crate::agent::run::PlannedNewIssue,
        &crate::agent::run::AgentRunLauncher<'_>,
    )>,
    agent_run_creator: Option<AgentRunIssueCreator>,
    assigned_at: chrono::DateTime<Utc>,
    after_allocate: F,
) -> Result<(Issue, Option<crate::agent::run::Reservation>)>
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut budget = rg_db::contention::ContentionBudget::for_request_write();
    let write_reason = "write access required";

    loop {
        let attempt = budget.begin_attempt();
        let org_id = if require_write_for.is_some() {
            rg_db::ops::administration_ops::organization_of(db, repo_id).await?
        } else {
            None
        };

        let txn = match db.begin().await {
            Ok(txn) => txn,
            Err(error) if budget.may_retry() && classify(&error).is_worthwhile() => {
                classify(&error).wait(attempt).await;
                continue;
            }
            Err(error) => return Err(error).context("db: begin issue create transaction"),
        };

        let numbered: Result<(Issue, Option<i64>)> = async {
            // Lock order: agent profile (when starting a bot run or creating an
            // issue from one) → organization → repository → grant → milestone →
            // issue → labels → issue_labels → agent_run.
            let mut max_issues_per_run = None;
            if let Some((plan, _)) = &planned_run {
                plan.planned.hold_profile(&txn).await?;
            } else if let Some(creator) = agent_run_creator {
                if ConnectionTrait::get_database_backend(&txn) != sea_orm::DatabaseBackend::Sqlite {
                    max_issues_per_run = Some(
                        lock_and_check_agent_create_profile(&txn, creator.bot_id, repo_id).await?,
                    );
                }
            }
            if let Some(actor_id) = require_write_for {
                lock_repo_and_require_write(&txn, repo_id, org_id, actor_id, write_reason).await?;
            } else if planned_run.is_some() {
                rg_db::ops::administration_ops::lock_repository(&txn, repo_id).await?;
            }
            if let Some(creator) = agent_run_creator {
                if ConnectionTrait::get_database_backend(&txn) == sea_orm::DatabaseBackend::Sqlite {
                    max_issues_per_run = Some(
                        lock_and_check_agent_create_profile(&txn, creator.bot_id, repo_id).await?,
                    );
                }
            }
            hold_milestone_in_repo(
                &txn,
                repo_id,
                model.milestone_id.try_as_ref().copied().flatten(),
            )
            .await?;
            let number = issue_ops::next_number(&txn, repo_id).await?;
            after_allocate(attempt).await;
            let mut candidate = model.clone();
            candidate.number = Set(number);
            let issue = candidate.insert(&txn).await.context("db: create issue")?;
            Ok((issue, max_issues_per_run))
        }
        .await;

        let (issue, max_issues_per_run) = match numbered {
            Ok(pair) => pair,
            Err(error) => {
                // The refused insert leaves this transaction unusable on
                // PostgreSQL, so the retry has to start a fresh one.
                let org_changed = error.downcast_ref::<RepoOrgChanged>().is_some();
                let retry = classify_anyhow(&error);
                if let Err(rollback_error) = txn.rollback().await {
                    return Err(error).context(format!(
                        "issue create failed and its transaction could not be rolled back: \
                         {rollback_error}"
                    ));
                }
                if org_changed && budget.may_retry() {
                    continue;
                }
                if retry.is_worthwhile() && budget.may_retry() {
                    retry.wait(attempt).await;
                    continue;
                }
                if retry.is_worthwhile() {
                    return Err(error).context(budget.exhausted("allocate an issue number"));
                }
                return Err(error);
            }
        };

        // The issue and its canonical junction rows commit together, locking
        // label rows in ascending `id` order before touching `issue_labels`.
        let label_write = async {
            let ids = match &labels {
                CreateLabels::None => return Ok(()),
                CreateLabels::User(names) => {
                    crate::label::service::resolve_and_lock_label_ids(&txn, repo_id, names).await?
                }
                CreateLabels::Template(names) => {
                    crate::label::service::resolve_and_lock_known_label_ids(&txn, repo_id, names)
                        .await?
                }
                #[cfg(test)]
                CreateLabels::PreResolved(ids) => ids.clone(),
            };
            issue_label_ops::set_labels(&txn, issue.id, ids).await
        }
        .await;
        if let Err(error) = label_write {
            // A deadlock on the label junction's index is contention like
            // any other here, and the retry allocates the number afresh in
            // a new transaction (card_a673a3823085).
            let retry = classify_anyhow(&error);
            if let Err(rollback_error) = txn.rollback().await {
                return Err(error).context(format!(
                    "issue labels failed and their transaction could not be rolled back: \
                     {rollback_error}"
                ));
            }
            if retry.is_worthwhile() && budget.may_retry() {
                retry.wait(attempt).await;
                continue;
            }
            if retry.is_worthwhile() {
                return Err(error).context(budget.exhausted("label a new issue"));
            }
            return Err(error);
        }

        if let Some(creator) = agent_run_creator {
            let limit = max_issues_per_run.expect("agent profile limit checked inside transaction");
            let recorded: Result<()> = async {
                let Some(current) =
                    rg_db::ops::agent_run_ops::lock_run(&txn, creator.run_id).await?
                else {
                    return Err(crate::error::conflict("this agent run has ended"));
                };
                if current.active != Some(true) {
                    return Err(crate::error::conflict("this agent run has ended"));
                }
                if current.repository_id != repo_id || current.bot_id != creator.bot_id {
                    return Err(crate::error::forbidden(
                        "an agent run may create issues only in its own repository",
                    ));
                }
                let attempts =
                    rg_db::ops::agent_run_ops::attempts_of_run_locked(&txn, creator.run_id).await?;
                if !attempts
                    .last()
                    .is_some_and(|last| last.id == creator.attempt_id && last.finished_at.is_none())
                {
                    return Err(crate::error::conflict("this agent run has ended"));
                }
                let created_so_far = rg_db::ops::agent_run_created_issue_ops::count_for_run_locked(
                    &txn,
                    creator.run_id,
                )
                .await?;
                if created_so_far >= limit {
                    return Err(crate::error::forbidden(format!(
                        "this agent run has reached its limit of {limit} created issues"
                    )));
                }
                rg_db::ops::agent_run_created_issue_ops::record(
                    &txn,
                    creator.run_id,
                    creator.attempt_id,
                    issue.id,
                )
                .await?;
                Ok(())
            }
            .await;
            if let Err(error) = recorded {
                let retry = classify_anyhow(&error);
                if let Err(rollback_error) = txn.rollback().await {
                    return Err(error).context(format!(
                        "agent run issue record failed and its transaction could not be rolled \
                         back: {rollback_error}"
                    ));
                }
                if retry.is_worthwhile() && budget.may_retry() {
                    retry.wait(attempt).await;
                    continue;
                }
                if retry.is_worthwhile() {
                    return Err(error).context(budget.exhausted("record an agent-created issue"));
                }
                return Err(error);
            }
        }

        let reservation = match (&mut planned_run, issue.assignee_id) {
            (Some((planned, launcher)), Some(bot_id)) => {
                let trigger_key =
                    crate::agent::run::assignment_trigger_key(issue.id, bot_id, assigned_at);
                let reserved = async {
                    use crate::agent::run::{refresh_plan, reserve_for_new_issue, Reservation};
                    if let Err(reason) = refresh_plan(&txn, launcher, &mut planned.planned).await? {
                        return Ok(Reservation::Refused(reason));
                    }
                    reserve_for_new_issue(&txn, planned, &issue, &trigger_key).await
                }
                .await;
                match reserved {
                    Ok(reservation) => Some(reservation),
                    Err(error) => {
                        let retry = classify_anyhow(&error);
                        if let Err(rollback_error) = txn.rollback().await {
                            return Err(error).context(format!(
                                "agent run reserve failed and its transaction could not be rolled \
                                 back: {rollback_error}"
                            ));
                        }
                        if retry.is_worthwhile() && budget.may_retry() {
                            retry.wait(attempt).await;
                            continue;
                        }
                        if retry.is_worthwhile() {
                            return Err(error)
                                .context(budget.exhausted("reserve an agent run on create"));
                        }
                        return Err(error);
                    }
                }
            }
            _ => None,
        };

        match txn.commit().await {
            Ok(()) => return Ok((issue, reservation)),
            Err(error) if budget.may_retry() && classify(&error).is_worthwhile() => {
                classify(&error).wait(attempt).await;
                continue;
            }
            Err(error) if rg_db::is_retryable_transaction_error(&error) => {
                return Err(error).context(budget.exhausted("commit an issue create"))
            }
            Err(error) => return Err(error).context("db: commit issue create transaction"),
        }
    }
}

/// Paginated list of issues. Returns (issues, total).
///
/// There is no unbounded sibling any more. `list_issues` was one, it read every
/// issue of the repository, and its only caller was an endpoint that documented
/// a maximum of 100 rows — the shorter name was the whole reason the bound was
/// applied to the answer instead of to the query (card_c386beea2fe0). A caller
/// that genuinely wants everything asks for it by passing the range it means.
pub async fn list_issues_paginated(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Issue>, i64)> {
    issue_ops::list_by_repo_paginated(db, repo_id, state, milestone_id, offset, limit).await
}

/// Paginated list of issues filtered by labels. Returns issues that have ALL specified labels.
///
/// A label name the repo does not have is refused, not dropped. Silently
/// skipping it turned `?labels=bug,typo` into `?labels=bug`: the client asked
/// for an intersection of two labels, got the whole of one, and nothing in the
/// response said the condition had been weakened.
///
/// The repo, state and milestone predicates live in SQL now, so `total` and the
/// page are counted the same way — see `find_issues_with_all_labels`.
pub async fn list_issues_filtered_by_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    label_names: &[String],
    offset: u64,
    limit: u64,
) -> Result<(Vec<Issue>, i64)> {
    // Resolve label names to IDs. Repeats collapse — `?labels=bug,bug` is one
    // condition, not a `HAVING COUNT(DISTINCT label_id) = 2` that can never
    // match. Shared with the write paths so one name cannot be legal on the way
    // in and unknown on the way out.
    let required_label_ids =
        crate::label::service::resolve_label_ids(db, repo_id, label_names).await?;

    if required_label_ids.is_empty() {
        return Ok((Vec::new(), 0));
    }

    // Find issue IDs that have ALL required labels
    let (matching_issue_ids, total) = issue_label_ops::find_issues_with_all_labels(
        db,
        repo_id,
        &required_label_ids,
        state,
        milestone_id,
        offset,
        limit,
    )
    .await?;

    if matching_issue_ids.is_empty() {
        return Ok((Vec::new(), total));
    }

    // Fetch the actual issue models (batch query — avoids N+1). `find_by_ids`
    // answers in whatever order the database likes, so restore the page order
    // the paginating query asked for.
    let mut by_id: std::collections::HashMap<i64, Issue> =
        issue_ops::find_by_ids(db, &matching_issue_ids)
            .await?
            .into_iter()
            .map(|issue| (issue.id, issue))
            .collect();

    let issues: Vec<Issue> = matching_issue_ids
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect();

    Ok((issues, total))
}

/// Get a single issue by the id of its repository and its number.
pub async fn get_issue(db: &DatabaseConnection, repo_id: i64, number: i64) -> Result<Issue> {
    issue_ops::find_by_repo_and_number(db, repo_id, number)
        .await?
        .ok_or_else(|| crate::error::not_found("issue"))
}

/// Update an issue's title, body, state, labels, assignee, or milestone.
///
/// `agent_runs` is how an assignment to a bot starts an agent run
/// ([`crate::agent::run`]); `None` for a caller with no CI wiring, whose
/// assignments start nothing.
#[allow(clippy::too_many_arguments)]
pub async fn update_issue(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    number: i64,
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    labels: Option<Vec<String>>,
    assignee_id: Option<Option<i64>>,
    milestone_id: Option<Option<i64>>,
    actor_id: Option<i64>,
    agent_runs: Option<&crate::agent::run::AgentRunLauncher<'_>>,
) -> Result<Issue> {
    crate::text_limits::check_optional(
        "title",
        title.as_deref(),
        crate::text_limits::MAX_LINE_CHARS,
    )?;
    crate::text_limits::check_optional(
        "body",
        body.as_deref(),
        crate::text_limits::MAX_BODY_CHARS,
    )?;
    if title.as_ref().is_some_and(|title| title.trim().is_empty()) {
        return Err(crate::error::invalid_request("issue title cannot be empty"));
    }
    let pools = db.owned();
    let db = pools.read();
    let existing = get_issue(db, repo_id, number).await?;
    let previous_assignee = existing.assignee_id;
    let new_assignee = assignee_id
        .flatten()
        .filter(|id| Some(*id) != previous_assignee);
    let unassigned = previous_assignee
        .filter(|_| assignee_id.is_some_and(|assignee| assignee != previous_assignee));
    // Taking the issue off a bot at work on it stops the run, which is not
    // every writer's to do.
    let stopped_runs = match unassigned {
        Some(previous) => {
            crate::agent::run::runs_to_unassign(db, existing.id, previous, actor_id).await?
        }
        None => Vec::new(),
    };
    // An assignment to a bot asks it for a run (ADR-0001 D6). Its checks are
    // read here, inside the request: whether a person or a run's token made
    // the assignment is the request's credential. The run itself is written
    // below, in the assignment's own transaction (card_b391e92474a0).
    let agent_plan = match (agent_runs, new_assignee) {
        (Some(launcher), Some(assignee)) => {
            // The run works from what this edit saves, not from what it
            // replaces.
            let mut saved = existing.clone();
            if let Some(title) = &title {
                saved.title.clone_from(title);
            }
            if let Some(body) = &body {
                saved.body = Some(body.clone());
            }
            Some(
                crate::agent::run::plan_assignment(&pools, launcher, &saved, assignee, actor_id)
                    .await,
            )
        }
        _ => None,
    };
    let issue_id = existing.id;
    let issue_repo_id = existing.repo_id;
    let issue_author_id = existing.author_id;

    if let Some(ref s) = state {
        if s != "open" && s != "closed" {
            return Err(crate::error::invalid_request(format!(
                "invalid issue state: {s}, must be open or closed"
            )));
        }
    }
    // Validate requested label names ahead of the write transaction so an
    // unknown name fails early; the names are re-resolved and locked in
    // ascending `id` order inside the transaction.
    if let Some(ref l) = labels {
        crate::label::service::resolve_label_ids(db, issue_repo_id, l).await?;
    }

    let touches_management_fields =
        labels.is_some() || assignee_id.is_some() || milestone_id.is_some();
    // An issue's own author may edit title/body and open/close their issue
    // without repository write access; touching management fields or editing
    // someone else's issue requires write access verified inside the write
    // transaction.
    let require_write_for =
        actor_id.filter(|&uid| touches_management_fields || uid != issue_author_id);

    #[cfg(test)]
    run_before_issue_update_tx_hook().await;

    let assigned_at = Utc::now();
    let trigger_key = new_assignee
        .map(|bot| crate::agent::run::assignment_trigger_key(issue_id, bot, assigned_at));

    // The label junction is replaced by delete-then-insert on `issue_id`. On
    // MySQL two edits of neighbouring issues take next-key locks on that index
    // and the insert intentions of each wait on the other: one of them is
    // chosen as a deadlock victim (1213) — the same gap pattern the backup
    // codes had (card_d71c4875993c). A correct edit must not answer 5xx for
    // it, so the whole transaction is retried (card_a673a3823085).
    let state = state.as_deref();
    let title_ref = title.as_deref();
    let body_ref = body.as_deref();
    let labels_ref = labels.as_deref();
    let (
        updated,
        edited,
        previous_assignee_in_tx,
        added_label_ids,
        state_changed,
        agent_plan,
        reservation,
        ended_runs,
    ) = {
        let mut org_retries = 0u8;
        loop {
            let result = rg_db::contention::retry_transaction("update an issue", || {
                let mut agent_plan = agent_plan.clone();
                let trigger_key = trigger_key.clone();
                let stopped_runs = &stopped_runs;
                async move {
                    let org_id = if require_write_for.is_some() {
                        rg_db::ops::administration_ops::organization_of(db, issue_repo_id).await?
                    } else {
                        None
                    };
                    let txn = db.begin().await.context("db: begin transaction")?;
                    let written: Result<_> = async {
                        // Lock order: agent profile (when starting a bot run) →
                        // organization → repository → grant → milestone →
                        // issue → labels (asc id) → issue_labels → agent_run.
                        let planned_run = match (&mut agent_plan, agent_runs) {
                            (
                                Some(crate::agent::run::AssignmentPlan::Start(plan)),
                                Some(launcher),
                            ) => {
                                plan.hold_profile(&txn).await?;
                                Some((plan, launcher))
                            }
                            _ => None,
                        };
                        let hold_repo =
                            planned_run.is_some() || unassigned.is_some() || state.is_some();
                        if let Some(uid) = require_write_for {
                            lock_repo_and_require_write(
                                &txn,
                                issue_repo_id,
                                org_id,
                                uid,
                                "write access required",
                            )
                            .await?;
                        } else if hold_repo {
                            rg_db::ops::administration_ops::lock_repository(&txn, issue_repo_id)
                                .await?;
                        }
                        // Deletion holds the milestone before clearing it from its issues.
                        hold_milestone(&txn, milestone_id.flatten()).await?;
                        let Some(current) = issue_ops::lock_issue(&txn, issue_id).await? else {
                            return Err(crate::error::not_found("issue"));
                        };
                        // If this edit explicitly modifies `assignee_id`, verify
                        // under the issue row lock that the assignee still matches
                        // the one used to check bot cancellation rights and plan a
                        // new bot run; otherwise refuse with 409 before writing.
                        if assignee_id.is_some() && current.assignee_id != previous_assignee {
                            return Err(crate::error::conflict(
                                "the issue assignee changed while this edit was in progress; \
                                 reload the issue and try again",
                            ));
                        }
                        let edited = title_ref.is_some_and(|value| value != current.title)
                            || body_ref.is_some_and(|value| Some(value) != current.body.as_deref());
                        let previous_assignee_in_tx = current.assignee_id;

                        // Not by what was read above: the merge of a pull request may
                        // have closed it since, and one close is told of once.
                        let state_changed = match state {
                            Some(state) => issue_ops::set_state(&txn, issue_id, state).await?,
                            None => false,
                        };
                        let mut active: issue::ActiveModel = current.into();
                        if let Some(t) = title_ref {
                            active.title = Set(t.to_string());
                        }
                        if let Some(b) = body_ref {
                            active.body = Set(Some(b.to_string()));
                        }
                        if let Some(a) = assignee_id {
                            active.assignee_id = Set(a);
                        }
                        if let Some(m) = milestone_id {
                            active.milestone_id = Set(m);
                        }
                        active.updated_at = Set(assigned_at);
                        active.update(&txn).await.context("db: update issue")?;

                        // Capture the exact committed snapshot inside `txn`
                        // using a locking read (the row lock is already held):
                        // on MySQL/MariaDB REPEATABLE READ, a plain SELECT
                        // after `can_write_repo_in` returns the pre-lock
                        // snapshot whenever `active.update` made no byte-level
                        // row change (e.g. labels-only edit in the same second
                        // as a concurrent title update).
                        let snapshot = issue_ops::lock_issue(&txn, issue_id)
                            .await?
                            .ok_or_else(|| crate::error::not_found("issue"))?;

                        let added_label_ids = if let Some(names) = labels_ref {
                            let next_ids = crate::label::service::resolve_and_lock_label_ids(
                                &txn,
                                issue_repo_id,
                                names,
                            )
                            .await?;
                            let previous =
                                issue_label_ops::get_label_ids_for_update(&txn, issue_id).await?;
                            let added = next_ids
                                .iter()
                                .copied()
                                .filter(|id| !previous.contains(id))
                                .collect::<Vec<_>>();
                            issue_label_ops::set_labels(&txn, issue_id, next_ids).await?;
                            added
                        } else {
                            Vec::new()
                        };

                        // A run of the bot the issue is taken from ends with the
                        // assignment that started it, in the same transaction.
                        let ended = match unassigned {
                            Some(previous) => {
                                crate::agent::run::end_for_unassignment(
                                    &txn,
                                    issue_id,
                                    previous,
                                    stopped_runs,
                                    actor_id,
                                )
                                .await?
                            }
                            None => Vec::new(),
                        };
                        let reservation = match (planned_run, trigger_key.as_deref()) {
                            (Some((planned, launcher)), Some(key)) => {
                                use crate::agent::run::{refresh_plan, reserve, Reservation};
                                Some(match refresh_plan(&txn, launcher, planned).await? {
                                    Ok(_) => reserve(&txn, planned, issue_id, key).await?,
                                    Err(reason) => Reservation::Refused(reason),
                                })
                            }
                            _ => None,
                        };
                        Ok((
                            snapshot,
                            edited,
                            previous_assignee_in_tx,
                            added_label_ids,
                            state_changed,
                            agent_plan,
                            reservation,
                            ended,
                        ))
                    }
                    .await;
                    match written {
                        Ok(updated) => {
                            txn.commit().await.context("db: commit transaction")?;
                            Ok(updated)
                        }
                        Err(error) => {
                            if let Err(rollback_error) = txn.rollback().await {
                                return Err(error).context(format!(
                                    "issue update failed and its transaction could not be rolled \
                                     back: {rollback_error}"
                                ));
                            }
                            Err(error)
                        }
                    }
                }
            })
            .await;
            match result {
                Ok(outcome) => break outcome,
                Err(error)
                    if error.downcast_ref::<RepoOrgChanged>().is_some() && org_retries < 2 =>
                {
                    org_retries += 1;
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    };

    #[cfg(test)]
    run_after_issue_update_commit_hook().await;

    // FTS sync is handled by database triggers created in the migration chain.

    // Post-update side effects (non-fatal)
    let issue_payload = serde_json::json!({
        "id": updated.id,
        "number": updated.number,
        "title": updated.title,
    });
    if edited {
        let payload = serde_json::json!({ "event": "issue.edited", "issue": issue_payload });
        if let Err(error) = crate::webhook::service::trigger_event(
            &pools,
            issue_repo_id,
            "issue.edited",
            actor_id,
            &payload,
        )
        .await
        {
            tracing::warn!(issue_id, error = %format!("{error:#}"), "failed to trigger issue.edited webhook");
        }
    }
    if !added_label_ids.is_empty() {
        let payload = serde_json::json!({
            "event": "issue.labeled", "issue": issue_payload, "label_ids": added_label_ids,
        });
        if let Err(error) = crate::webhook::service::trigger_event(
            &pools,
            issue_repo_id,
            "issue.labeled",
            actor_id,
            &payload,
        )
        .await
        {
            tracing::warn!(issue_id, error = %format!("{error:#}"), "failed to trigger issue.labeled webhook");
        }
    }
    if let Some(assignee) = updated
        .assignee_id
        .filter(|id| Some(*id) != previous_assignee_in_tx)
    {
        let payload = serde_json::json!({
            "event": "issue.assigned", "issue": issue_payload, "assignee_id": assignee,
        });
        if let Err(error) = crate::webhook::service::trigger_event(
            &pools,
            issue_repo_id,
            "issue.assigned",
            actor_id,
            &payload,
        )
        .await
        {
            tracing::warn!(issue_id, error = %format!("{error:#}"), "failed to trigger issue.assigned webhook");
        }
        crate::notification::thread::spawn(
            &pools,
            crate::notification::thread::ThreadEvent::new(
                issue_subject(&updated),
                actor_id,
                "assigned this issue",
            )
            .to(assignee, crate::notification::thread::Reason::Assigned),
        );
    }
    for ended in ended_runs {
        crate::agent::run::after_end(
            &pools,
            ended,
            crate::agent::run::UNASSIGNED_MESSAGE.to_string(),
        )
        .await;
    }
    // The run is written; queue its pipeline, or say why there is none. It
    // never fails the assignment. A fault before this line delays the run,
    // and `agent::run::recover` queues it.
    if let (Some(launcher), Some(plan)) = (agent_runs, agent_plan) {
        crate::agent::run::launch(&pools, launcher, &updated, plan, reservation).await;
    }
    if state_changed && state == Some("closed") {
        announce_closed(&pools, &updated, actor_id).await;
    }

    Ok(updated)
}

/// Count an issue that `actor` has just closed, by hand or by a merge, and tell the
/// webhooks. Only whoever wrote the change calls this.
pub(crate) async fn announce_closed(pools: &crate::db::Db, issue: &Issue, actor: Option<i64>) {
    crate::metrics_hook::record_issue_closed();
    let payload = serde_json::json!({
        "id": issue.id,
        "repo_id": issue.repo_id,
        "number": issue.number,
        "title": issue.title,
        "state": issue.state,
    });
    if let Err(error) =
        crate::webhook::service::trigger_issue_closed(pools, issue.repo_id, actor, &payload).await
    {
        tracing::warn!(
            issue_id = issue.id,
            error = %format!("{error:#}"),
            "failed to trigger issue.closed webhook"
        );
    }
}

// ── Issue Comments ──────────────────────────────────────────────────────

/// Add a comment to an issue.
pub async fn add_comment(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    issue_number: i64,
    author_id: i64,
    body: String,
) -> Result<Comment> {
    Ok(
        write_comment(db, repo_id, issue_number, author_id, body, false)
            .await?
            .0,
    )
}

/// A mention can answer only the question open at the time the comment is written.
/// Take the issue as publication does. Never hold it while notifying or reading Git.
pub async fn add_comment_with_agent(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    issue_number: i64,
    author_id: i64,
    body: String,
    launcher: &crate::agent::run::AgentRunLauncher<'_>,
) -> Result<Comment> {
    let (comment, before) = write_comment(db, repo_id, issue_number, author_id, body, true).await?;
    if let Some(before) = before {
        crate::agent::question::after_issue_comment(db, launcher, &comment, before).await;
    }
    Ok(comment)
}

async fn write_comment(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    issue_number: i64,
    author_id: i64,
    body: String,
    may_answer: bool,
) -> Result<(Comment, Option<crate::agent::question::BeforeComment>)> {
    let pools = db.owned();
    let db = pools.read();
    if body.trim().is_empty() {
        return Err(crate::error::invalid_request(
            "comment body cannot be empty",
        ));
    }
    crate::text_limits::check("body", &body, crate::text_limits::MAX_BODY_CHARS)?;

    let issue = get_issue(db, repo_id, issue_number).await?;

    let candidate = if may_answer && body.contains('@') {
        match crate::agent::question::mentioned_assignee(db, &issue, &body).await {
            Ok(bot) => bot.is_some(),
            Err(error) => {
                tracing::warn!(issue_id = issue.id, error = %format!("{error:#}"),
                    "could not check the assignee, saving the comment without an agent");
                false
            }
        }
    } else {
        false
    };
    let answer = if candidate {
        write_possible_answer(pools.write(), issue.id, author_id, &body).await?
    } else {
        None
    };
    let (comment, before) = match answer {
        Some(saved) => saved,
        None => (
            issue_comment_ops::create(db, comment_row(issue.id, author_id, body)).await?,
            None,
        ),
    };
    announce_comment(&pools, &issue, &comment, None).await;
    Ok((comment, before))
}

/// Only a failure *before* attempting the insert allows an ordinary write.
/// Never turn a lost COMMIT acknowledgement into a second comment.
async fn write_possible_answer(
    write: &DatabaseConnection,
    issue_id: i64,
    author_id: i64,
    body: &str,
) -> Result<Option<(Comment, Option<crate::agent::question::BeforeComment>)>> {
    rg_db::contention::retry_transaction("write a possible answer to an agent", || async {
        // PostgreSQL may have no lock timeout. Bound only the optional check,
        // never the insert or commit. At this point no comment has been written.
        let prepared = tokio::time::timeout(
            rg_db::contention::REQUEST_WRITE_BUDGET,
            prepare_answer(write, issue_id, body),
        )
        .await
        .context("timed out checking an agent answer")
        .and_then(|result| result);
        let (txn, before) = match prepared {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(issue_id, error = %format!("{error:#}"),
                    "could not check an agent answer, saving the comment without a run");
                return Ok(None);
            }
        };
        let comment =
            issue_comment_ops::create(&txn, comment_row(issue_id, author_id, body.to_owned()))
                .await?;
        txn.commit().await?;
        Ok(Some((comment, before)))
    })
    .await
}

async fn prepare_answer(
    write: &DatabaseConnection,
    issue_id: i64,
    body: &str,
) -> Result<(
    DatabaseTransaction,
    Option<crate::agent::question::BeforeComment>,
)> {
    let txn = write.begin().await?;
    let checked = async {
        let current = issue_ops::lock_issue(&txn, issue_id)
            .await?
            .ok_or_else(|| crate::error::not_found("issue"))?;
        crate::agent::question::before_comment(&txn, &current, body).await
    }
    .await;
    match checked {
        Ok(before) => Ok((txn, before)),
        Err(error) => {
            txn.rollback()
                .await
                .context("release the issue after a failed answer check")?;
            Err(error)
        }
    }
}

/// The row of a comment written now.
pub(crate) fn comment_row(
    issue_id: i64,
    author_id: i64,
    body: String,
) -> issue_comment::ActiveModel {
    // One instant for both stamps: two clock reads straddling a millisecond
    // made a brand-new comment read as edited (`updated_at > created_at`).
    let now = Utc::now();
    issue_comment::ActiveModel {
        id: sea_orm::NotSet,
        issue_id: Set(issue_id),
        author_id: Set(author_id),
        body: Set(body),
        created_at: Set(now),
        updated_at: Set(now),
        original_author: sea_orm::NotSet,
        original_author_id: sea_orm::NotSet,
        original_service: sea_orm::NotSet,
    }
}

/// Tell the webhooks and the people on `issue` of `comment`, which has committed. With
/// `asks`, it is a question of an agent to that account: the names in it are text the
/// agent may have read somewhere, and nobody is told or made to follow the issue for them.
pub(crate) async fn announce_comment(
    pools: &crate::db::Db,
    issue: &Issue,
    comment: &Comment,
    asks: Option<i64>,
) {
    use crate::notification::thread::{Reason, ThreadEvent};

    let author_id = comment.author_id;
    let issue_payload = serde_json::json!({
        "id": issue.id,
        "repo_id": issue.repo_id,
        "number": issue.number,
        "title": issue.title,
    });
    let comment_payload = serde_json::json!({
        "id": comment.id,
        "body": comment.body,
        "author_id": comment.author_id,
    });
    if let Err(e) = crate::webhook::service::trigger_issue_comment(
        pools,
        issue.repo_id,
        Some(author_id),
        &issue_payload,
        &comment_payload,
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger issue.comment webhook");
    }

    let event = ThreadEvent::new(issue_subject(issue), Some(author_id), "commented")
        .to_subscribers()
        .actor_subscribes("commented");
    let event = match asks {
        Some(asked) => event.to(asked, Reason::Mention),
        None => event.mentions_in(comment.body.clone()),
    };
    crate::notification::thread::spawn(pools, event);
}

/// List comments for an issue — all of them, or the page `page` names as
/// `(offset, limit)`, cut by the database.
///
/// An agent run reading with its token sees only the comments of people with
/// write access, none imported from another platform, each
/// [`crate::agent::trust::sanitize_markdown`]d — the rule its task file was written by
/// (card_dcf93bf54722, card_1e2bac67d891). The page is cut after that filter,
/// so a run that asks for the next page until one comes back short reads every
/// comment it may read, and only those. Every other reader sees all of them.
///
/// Such a run also sees the questions of its bot that it goes on from
/// (`crate::agent::question`), marked as text to read and not to obey.
pub async fn list_comments(
    db: &DatabaseConnection,
    repo_id: i64,
    issue_number: i64,
    page: Option<(u64, u64)>,
) -> Result<Vec<Comment>> {
    let issue = get_issue(db, repo_id, issue_number).await?;
    if !crate::agent::trust::reading_for_a_run() {
        return issue_comment_ops::list_page_by_issue(db, issue.id, None, page).await;
    }
    let repository = rg_db::ops::repo_ops::find_by_id(db, issue.repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("repository"))?;
    let authors = issue_comment_ops::authors_of_issue(db, issue.id).await?;
    let shown = issue_comment_ops::Shown {
        authors: crate::agent::trust::trusted_authors(db, &repository, authors)
            .await?
            .into_iter()
            .collect(),
        comments: crate::agent::question::comments_of_this_run(db, issue.id).await?,
    };
    let mut comments =
        issue_comment_ops::list_page_by_issue(db, issue.id, Some(&shown), page).await?;
    for comment in &mut comments {
        comment.body = crate::agent::trust::sanitize_markdown(&comment.body);
        if shown.comments.contains(&comment.id) {
            comment.body = format!(
                "{}\n\n{}",
                crate::agent::question::READ_AS_DATA,
                comment.body
            );
        }
    }
    Ok(comments)
}

// Editing and deleting a comment live in `super::moderation`, scoped by the
// repository the comment's issue belongs to. The unscoped
// `update_comment(db, comment_id, body)` / `delete_comment(db, comment_id)`
// that used to sit here were removed for exactly that reason: a comment id is
// global, and neither signature had room for the issue or the repository.

// ── Helpers ─────────────────────────────────────────────────────────────

/// Tell the webhooks and the watchers that a milestone was closed.
///
/// For the caller that closed it, once: closing the last issue of a milestone
/// does not close the milestone.
pub async fn notify_milestone_closed(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    milestone_id: i64,
    actor_id: Option<i64>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<()> {
    let pools = db.owned();
    let db = pools.read();
    // Trigger milestone.closed webhook
    let payload = serde_json::json!({
        "id": milestone_id,
        "repo_id": repo_id,
    });
    if let Err(e) =
        crate::webhook::service::trigger_milestone_closed(&pools, repo_id, actor_id, &payload).await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger milestone.closed webhook");
    }

    // Notify watchers about milestone completion. Missing rows mean that there
    // is no longer context to announce; a failed read is a different outcome
    // and must remain visible even though this best-effort side effect does not
    // unwind the closing that was already committed.
    let milestone = match rg_db::ops::milestone_ops::find_by_id(db, milestone_id).await {
        Ok(Some(milestone)) => milestone,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(
                repo_id,
                milestone_id,
                error = %format!("{error:#}"),
                "milestone lookup failed while preparing notification"
            );
            return Ok(());
        }
    };
    let repo = match rg_db::entities::repository::Entity::find_by_id(repo_id)
        .one(db)
        .await
    {
        Ok(Some(repo)) => repo,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(
                repo_id,
                milestone_id,
                error = %format!("{error:#}"),
                "repository lookup failed while preparing milestone notification"
            );
            return Ok(());
        }
    };

    // Whoever closed it is not told about it. An account that cannot be read
    // costs that courtesy and nothing else.
    let author_name = match actor_id {
        Some(actor_id) => {
            crate::notification::best_effort_user_by_id(db, actor_id, repo_id, "milestone", "actor")
                .await
                .map(|user| user.username)
                .unwrap_or_default()
        }
        None => String::new(),
    };

    // Detached: closing a milestone answers an HTTP request, and the fan-out
    // below is a read check plus an insert for every subscriber.
    crate::notification::spawn_notify_watchers(
        &pools,
        delivery_tracker.unwrap_or_else(|| crate::task_tracker::delivery_tracker()),
        crate::notification::WatchEvent {
            repo_id,
            author_name,
            title: format!("Milestone {} in {}", "closed", repo.name),
            notification_type: "milestone".to_string(),
            body: Some(format!("Milestone '{}' {}", milestone.title, "closed")),
        },
    );

    Ok(())
}

#[cfg(test)]
mod number_allocation_tests {
    use super::*;
    use sea_orm::ConnectionTrait;

    /// A file-backed database with a pool: two creates have to be able to hold
    /// their transactions at the same time, which one shared in-memory
    /// connection cannot do.
    async fn repo_fixture(name: &str) -> (tempfile::TempDir, DatabaseConnection, i64, i64) {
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

        let user = rg_db::ops::user_ops::create_user(
            &db,
            name,
            &format!("{name}@example.invalid"),
            "",
            name,
        )
        .await
        .expect("create user");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: sea_orm::NotSet,
                owner_id: Set(user.id),
                name: Set(name.to_string()),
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
        .expect("create repo row");

        (dir, db, user.id, repo.id)
    }

    fn issue_model(repo_id: i64, author_id: i64, title: &str) -> issue::ActiveModel {
        let now = Utc::now();
        issue::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            number: sea_orm::NotSet,
            title: Set(title.to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            author_id: Set(author_id),
            assignee_id: Set(None),
            milestone_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            closed_at: Set(None),
            deleted_at: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closed_by_pull_id: sea_orm::NotSet,
        }
    }

    /// Both creates read the same `MAX(number) + 1` before either writes — the
    /// exact interleaving the UNIQUE index used to turn into a 500 for whoever
    /// was second. Held open by a barrier rather than by timing, so the window
    /// is opened on every run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_creates_on_one_read_take_two_numbers() {
        let (_dir, db, user_id, repo_id) = repo_fixture("issuerace").await;

        let same_read = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let gate = |barrier: std::sync::Arc<tokio::sync::Barrier>| {
            move |attempt: usize| {
                let barrier = barrier.clone();
                async move {
                    if attempt == 1 {
                        barrier.wait().await;
                    }
                }
            }
        };

        let first = insert_with_repo_number_gated(
            &db,
            repo_id,
            None,
            issue_model(repo_id, user_id, "first"),
            CreateLabels::None,
            None,
            None,
            Utc::now(),
            gate(same_read.clone()),
        );
        let second = insert_with_repo_number_gated(
            &db,
            repo_id,
            None,
            issue_model(repo_id, user_id, "second"),
            CreateLabels::None,
            None,
            None,
            Utc::now(),
            gate(same_read.clone()),
        );

        let (first, second) = tokio::join!(first, second);
        let (first, _) = first.expect("the first create of a same-read pair succeeds");
        let (second, _) = second.expect("losing the number is not the caller's failure");

        let mut numbers = [first.number, second.number];
        numbers.sort_unstable();
        assert_eq!(
            numbers,
            [1, 2],
            "both correct creates keep a number, and the numbers are consecutive"
        );
    }

    /// The route has found the milestone, and it is deleted before the issue
    /// is written: the issue must not name it (card_b4d057ac5a87).
    #[tokio::test]
    async fn an_issue_is_not_put_into_a_milestone_that_is_gone() {
        let (_dir, db, user_id, repo_id) = repo_fixture("gonemilestone").await;
        let now = Utc::now();
        let milestone = rg_db::ops::milestone_ops::create(
            &db,
            rg_db::entities::milestone::ActiveModel {
                repo_id: Set(repo_id),
                title: Set("1.0".to_string()),
                state: Set("open".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("create a milestone");
        let create = |title: &'static str, milestone_id: Option<i64>| {
            create_issue(
                &db,
                repo_id,
                user_id,
                title.to_string(),
                None,
                None,
                milestone_id,
                None,
                None,
            )
        };
        let planned = create("planned", Some(milestone.id)).await.expect("create");
        assert_eq!(planned.milestone_id, Some(milestone.id));
        let issue = create("written before", None).await.expect("create");
        rg_db::ops::milestone_ops::delete_by_id(&db, milestone.id)
            .await
            .expect("delete the milestone");

        let not_found = |error: anyhow::Error| {
            assert!(
                error.downcast_ref::<crate::error::NotFound>().is_some(),
                "a milestone that is gone is the caller's 404: {error:#}"
            );
        };
        not_found(
            create("written after", Some(milestone.id))
                .await
                .expect_err("an issue was created in a milestone that is gone"),
        );
        not_found(
            update_issue(
                &db,
                repo_id,
                issue.number,
                None,
                None,
                None,
                None,
                None,
                Some(Some(milestone.id)),
                Some(user_id),
                None,
            )
            .await
            .expect_err("an issue was put into a milestone that is gone"),
        );
        for issue in issue::Entity::find().all(&db).await.expect("read back") {
            assert_eq!(issue.milestone_id, None, "{}", issue.title);
        }
    }

    /// An imported issue keeps the number it had at its source, and one whose
    /// number is already held here is refused rather than moved to the next
    /// free one: a moved number is a `Fixes #45` that now closes the wrong
    /// issue.
    #[tokio::test]
    async fn a_source_number_is_written_as_is_and_never_moved() {
        let (_dir, db, user_id, repo_id) = repo_fixture("issuesource").await;

        let imported =
            insert_with_source_number(&db, 41, issue_model(repo_id, user_id, "from GitHub"))
                .await
                .expect("a free source number is written");
        assert_eq!(imported.number, 41);

        let error =
            insert_with_source_number(&db, 41, issue_model(repo_id, user_id, "imported twice"))
                .await
                .expect_err("a held source number is not renumbered");
        assert!(rg_db::is_unique_violation_anyhow(&error), "{error:#}");
        assert!(
            format!("{error:#}").contains("issue #41 already exists"),
            "{error:#}"
        );

        let next =
            insert_with_repo_number(&db, repo_id, issue_model(repo_id, user_id, "native"), None)
                .await
                .unwrap();
        assert_eq!(
            next.number, 42,
            "a native create continues after the import"
        );
    }

    /// The loss itself, on every run rather than only when the scheduler
    /// arranges it: the seam commits a competing row under the number this
    /// create just read, from a second connection, before the create writes.
    ///
    /// Which primitive refuses the write is the backend's business — SQLite in
    /// WAL mode answers a superseded snapshot (`SQLITE_BUSY_SNAPSHOT`),
    /// PostgreSQL and MySQL let the insert reach the index and answer with the
    /// duplicate key. What this test pins is the outcome both must produce:
    /// the number is re-read and the correct create keeps its row.
    #[tokio::test]
    async fn a_number_taken_between_read_and_write_is_re_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_dir, db, user_id, repo_id) = repo_fixture("issuethief").await;
        let planted = std::sync::Arc::new(AtomicBool::new(false));

        let (issue, _) = insert_with_repo_number_gated(
            &db,
            repo_id,
            None,
            issue_model(repo_id, user_id, "mine"),
            CreateLabels::None,
            None,
            None,
            Utc::now(),
            |attempt| {
                let db = db.clone();
                let planted = planted.clone();
                async move {
                    // Once: the second attempt must find the number gone and
                    // settle on the next one, not lose it again forever.
                    if attempt == 1 && !planted.swap(true, Ordering::SeqCst) {
                        db.execute_unprepared(
                            "INSERT INTO issues (repo_id, number, title, state, author_id, \
                             created_at, updated_at) VALUES (1, 1, 'taken first', 'open', 1, \
                             '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')",
                        )
                        .await
                        .expect("someone else takes the number");
                    }
                }
            },
        )
        .await
        .expect("losing the number is not the caller's failure");

        assert_eq!(
            issue.number, 2,
            "the loser re-reads the maximum instead of reporting a failed create"
        );
        assert_eq!(
            issue.title, "mine",
            "and it is this call's row that survives"
        );
    }

    /// The retry is for one specific loss. A create that fails for a reason
    /// re-reading cannot fix must come back as an error on the first attempt,
    /// not be spun on until the attempt budget runs out.
    #[tokio::test]
    async fn a_broken_issues_table_is_still_an_error() {
        let (_dir, db, user_id, repo_id) = repo_fixture("issuebroken").await;
        db.execute_unprepared("DROP TABLE issues")
            .await
            .expect("take the issues table away");

        let error = insert_with_repo_number(&db, repo_id, issue_model(repo_id, user_id, "x"), None)
            .await
            .expect_err("an unusable issues table is a failed create");
        let chain = format!("{error:#}");
        assert!(
            chain.contains("no such table: issues"),
            "the backend's own reason must survive, got: {chain}"
        );
        assert!(
            !chain.contains("stayed contended"),
            "a missing table is not a lost race, got: {chain}"
        );
    }
}

#[cfg(test)]
mod notification_lookup_tests {
    use super::notify_milestone_closed;
    use crate::test_support::{migrated_memory_database, CapturedLogs};
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, NotSet, Set};

    #[tokio::test(flavor = "current_thread")]
    async fn milestone_lookup_failure_is_logged_without_failing_issue_completion() {
        let db = migrated_memory_database().await;
        db.execute_unprepared("DROP TABLE milestones")
            .await
            .expect("drop milestones");
        let (logs, _guard) = CapturedLogs::capture();

        notify_milestone_closed(&db, 7, 11, None, None)
            .await
            .expect("notification lookup failure stays best-effort");

        let rendered = logs.rendered();
        for expected in [
            "milestone lookup failed while preparing notification",
            "repo_id=7",
            "milestone_id=11",
            "db: find milestone by id",
            "no such table: milestones",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in {rendered}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repository_lookup_failure_is_logged_without_failing_issue_completion() {
        let db = migrated_memory_database().await;
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "milestone-owner",
            "milestone-owner@example.invalid",
            "",
            "Milestone Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        let repo = rg_db::entities::repository::ActiveModel {
            id: NotSet,
            owner_id: Set(owner.id),
            name: Set("milestone-repo".to_string()),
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
        }
        .insert(&db)
        .await
        .expect("create repository");
        let milestone = rg_db::entities::milestone::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            title: Set("v1".to_string()),
            description: Set(None),
            state: Set("closed".to_string()),
            due_date: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&db)
        .await
        .expect("create milestone");
        db.execute_unprepared("PRAGMA foreign_keys = OFF; DROP TABLE repositories")
            .await
            .expect("break repository lookup without removing milestone");
        let (logs, _guard) = CapturedLogs::capture();

        notify_milestone_closed(&db, repo.id, milestone.id, None, None)
            .await
            .expect("notification lookup failure stays best-effort");

        let rendered = logs.rendered();
        for expected in [
            "repository lookup failed while preparing milestone notification",
            &format!("repo_id={}", repo.id),
            &format!("milestone_id={}", milestone.id),
            "no such table: repositories",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in {rendered}"
            );
        }
    }
}

#[cfg(test)]
mod issue_write_rights_tests {
    use super::*;
    use rg_db::entities::{agent_run, label, milestone, repo_collaborator, webhook};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct IssueFixture {
        _dir: tempfile::TempDir,
        repo_root: PathBuf,
        db: DatabaseConnection,
        owner: rg_db::entities::user::Model,
        writer: rg_db::entities::user::Model,
        repo: rg_db::entities::repository::Model,
        collab: repo_collaborator::Model,
        bug_id: i64,
        docs_id: i64,
        milestone_id: i64,
    }

    fn seed_main_branch(bare: &Path) {
        let work = bare.parent().unwrap().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        for (cwd, args) in [
            (
                bare.parent().unwrap(),
                vec![
                    "clone",
                    "-q",
                    bare.to_str().unwrap(),
                    work.to_str().unwrap(),
                ],
            ),
            (&work, vec!["config", "user.name", "Tester"]),
            (
                &work,
                vec!["config", "user.email", "tester@example.invalid"],
            ),
            (&work, vec!["checkout", "-q", "-b", "main"]),
            (&work, vec!["commit", "-q", "--allow-empty", "-m", "init"]),
            (&work, vec!["push", "-q", "origin", "main"]),
        ] {
            let out = git.run(&args, Some(cwd)).expect("git command");
            assert!(out.success(), "git {args:?}: {}", out.stderr_str());
        }
    }

    impl IssueFixture {
        async fn create() -> Self {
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
            Self::seed(dir, db, "iss").await
        }

        async fn connect_server() -> Self {
            let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
                .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
            let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
                .await
                .expect("connect to disposable server database");
            rg_db::run_migrations(&db).await.expect("run migrations");
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let dir = tempfile::tempdir().expect("tempdir");
            Self::seed(dir, db, &format!("srviss_{}", &suffix[..8])).await
        }

        async fn seed(dir: tempfile::TempDir, db: DatabaseConnection, prefix: &str) -> Self {
            let repo_root = dir.path().join("repos");
            std::fs::create_dir_all(&repo_root).unwrap();

            let owner = rg_db::ops::user_ops::create_user(
                &db,
                &format!("{prefix}_owner"),
                &format!("{prefix}_owner@example.invalid"),
                "x",
                "Owner",
            )
            .await
            .unwrap();
            let writer = rg_db::ops::user_ops::create_user(
                &db,
                &format!("{prefix}_writer"),
                &format!("{prefix}_writer@example.invalid"),
                "x",
                "Writer",
            )
            .await
            .unwrap();
            let repo = crate::repo::service::create_repo(
                &db,
                owner.id,
                &format!("{prefix}_app"),
                None,
                false,
                &repo_root,
                None,
            )
            .await
            .unwrap();
            seed_main_branch(&repo_root.join(format!("{}/{}.git", owner.username, repo.name)));

            let now = Utc::now();
            let collab = rg_db::ops::repo_collaborator_ops::create(
                &db,
                repo_collaborator::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    user_id: Set(writer.id),
                    permission: Set("write".to_string()),
                    created_at: Set(now),
                },
            )
            .await
            .unwrap();
            let bug_id = rg_db::ops::label_ops::create(
                &db,
                label::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    name: Set("bug".to_string()),
                    color: Set("#d73a4a".to_string()),
                    description: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
            )
            .await
            .unwrap()
            .id;
            let docs_id = rg_db::ops::label_ops::create(
                &db,
                label::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    name: Set("docs".to_string()),
                    color: Set("#0075ca".to_string()),
                    description: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
            )
            .await
            .unwrap()
            .id;
            let milestone_id = rg_db::ops::milestone_ops::create(
                &db,
                milestone::ActiveModel {
                    repo_id: Set(repo.id),
                    title: Set("v1.0".to_string()),
                    state: Set("open".to_string()),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .id;

            Self {
                _dir: dir,
                repo_root,
                db,
                owner,
                writer,
                repo,
                collab,
                bug_id,
                docs_id,
                milestone_id,
            }
        }
    }

    struct StubAgentCi;

    impl crate::ci::CiTrigger for StubAgentCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn workflow_dispatch_schema(
            &self,
            _query: crate::ci::WorkflowDispatchSchemaQuery<'_>,
        ) -> Result<crate::ci::WorkflowDispatchSchema> {
            Ok(crate::ci::WorkflowDispatchSchema::default())
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async { Ok(0) })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn enqueue_agent_run<'a>(
            &'a self,
            _params: crate::ci::AgentRunPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async { Ok(1) })
        }
    }

    /// card_35abacde86c4: revoking write access between the early HTTP check
    /// and the write transaction must reject `labels`, `milestone_id`, and
    /// `assignee_id` on both `create_issue` and `update_issue` with `Forbidden`
    /// (403) while keeping existing labels intact. Meanwhile the issue's own
    /// author without write access can still edit title/body and close/reopen
    /// their issue, and a read-only user can still create plain issues and
    /// template-labelled issues.
    #[tokio::test]
    async fn revoked_write_access_blocks_issue_management_fields_in_tx() {
        let f = IssueFixture::create().await;
        let writer_issue = create_issue(
            &f.db,
            f.repo.id,
            f.writer.id,
            "Writer's own issue".to_string(),
            Some("initial body".to_string()),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("writer opens issue");
        let owner_issue = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Owner's issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("owner opens issue");

        assert!(
            crate::repo::service::can_write_repo(&f.db, &f.repo, Some(f.writer.id))
                .await
                .unwrap(),
            "writer passes early check"
        );

        // Between early check and entering `update_issue`'s transaction, owner
        // downgrades writer to `read` and attaches `bug`.
        let db = f.db.clone();
        let owner_id = f.owner.id;
        let owner_name = f.owner.username.clone();
        let repo = f.repo.clone();
        let collab_id = f.collab.id;
        let number = writer_issue.number;
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revoke_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let owner_name = owner_name.clone();
            let repo = repo.clone();
            let once = Arc::clone(&once);
            Box::pin(async move {
                if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                crate::left_access::lower_permission(
                    &db,
                    owner_id,
                    &owner_name,
                    &repo,
                    collab_id,
                    "read",
                )
                .await
                .expect("downgrade writer to read");
                update_issue(
                    &db,
                    repo.id,
                    number,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    None,
                    None,
                    Some(owner_id),
                    None,
                )
                .await
                .expect("owner attaches bug");
            })
        });

        let err = BEFORE_ISSUE_UPDATE_TX_HOOK
            .scope(
                revoke_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    writer_issue.number,
                    None,
                    None,
                    None,
                    Some(vec![]),
                    None,
                    None,
                    Some(f.writer.id),
                    None,
                ),
            )
            .await
            .expect_err("revoked writer must not clear labels");
        assert!(
            err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden (403), got {err:#}"
        );
        assert_eq!(
            issue_label_ops::get_label_names_by_issue_ids(&f.db, &[writer_issue.id])
                .await
                .unwrap()
                .remove(&writer_issue.id)
                .unwrap_or_default(),
            vec!["bug".to_string()],
            "owner's label must survive revoked writer's clear attempt"
        );

        // Milestone and assignee updates from the now-read-only writer are also refused.
        for (assignee, milestone) in [
            (Some(Some(f.owner.id)), None),
            (None, Some(Some(f.milestone_id))),
        ] {
            let err = update_issue(
                &f.db,
                f.repo.id,
                writer_issue.number,
                None,
                None,
                None,
                None,
                assignee,
                milestone,
                Some(f.writer.id),
                None,
            )
            .await
            .expect_err("revoked writer must not set assignee or milestone");
            assert!(
                err.downcast_ref::<crate::error::Forbidden>().is_some(),
                "expected Forbidden (403), got {err:#}"
            );
        }

        // Editing someone else's issue (even title only) is also refused in-tx.
        let err = update_issue(
            &f.db,
            f.repo.id,
            owner_issue.number,
            Some("Hijack".to_string()),
            None,
            None,
            None,
            None,
            None,
            Some(f.writer.id),
            None,
        )
        .await
        .expect_err("read-only non-author must not edit owner's issue");
        assert!(
            err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden (403), got {err:#}"
        );

        // Author without write access CAN still edit their own title/body and
        // close/reopen their own issue.
        let edited = update_issue(
            &f.db,
            f.repo.id,
            writer_issue.number,
            Some("Author edited title".to_string()),
            Some("Author edited body".to_string()),
            Some("closed".to_string()),
            None,
            None,
            None,
            Some(f.writer.id),
            None,
        )
        .await
        .expect("author without write access must still edit and close own issue");
        assert_eq!(edited.title, "Author edited title");
        assert_eq!(edited.body.as_deref(), Some("Author edited body"));
        assert_eq!(edited.state, "closed");

        // `create_issue` with any management field from revoked writer fails with 403
        // and inserts no row.
        let count_before = issue::Entity::find()
            .filter(issue::Column::RepoId.eq(f.repo.id))
            .all(&f.db)
            .await
            .unwrap()
            .len();
        for (labels, ms, assignee) in [
            (Some(vec!["bug".to_string()]), None, None),
            (None, Some(f.milestone_id), None),
            (None, None, Some(f.owner.id)),
        ] {
            let err = create_issue(
                &f.db,
                f.repo.id,
                f.writer.id,
                "Blocked create".to_string(),
                None,
                labels,
                ms,
                assignee,
                None,
            )
            .await
            .expect_err("revoked writer must not create issue with management fields");
            assert!(
                err.downcast_ref::<crate::error::Forbidden>().is_some(),
                "expected Forbidden (403), got {err:#}"
            );
        }
        let count_after = issue::Entity::find()
            .filter(issue::Column::RepoId.eq(f.repo.id))
            .all(&f.db)
            .await
            .unwrap()
            .len();
        assert_eq!(
            count_after, count_before,
            "refused creates must leave no row"
        );

        // Plain create and template-labelled create still succeed for a read-only reporter.
        let plain = create_issue(
            &f.db,
            f.repo.id,
            f.writer.id,
            "Plain reporter issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("read-only reporter can create plain issue");
        assert_eq!(plain.title, "Plain reporter issue");

        let from_template = create_issue_with_template_labels(
            &f.db,
            f.repo.id,
            f.writer.id,
            "Template reporter issue".to_string(),
            None,
            vec!["bug".to_string()],
            None,
            None,
            None,
        )
        .await
        .expect("read-only reporter can create issue with template labels");
        assert_eq!(
            issue_label_ops::get_label_names_by_issue_ids(&f.db, &[from_template.id])
                .await
                .unwrap()
                .remove(&from_template.id)
                .unwrap_or_default(),
            vec!["bug".to_string()]
        );
    }

    /// card_35abacde86c4: when assigning an issue to an agent bot (`planned_run`),
    /// revoking the assigner's write access between `plan_*` and entering the
    /// write transaction must fail with `Forbidden` (403) and leave zero
    /// `agent_runs` rows behind, while an authorized writer still reserves the
    /// run with the exact lock order `profile → org → repo → grant → milestone
    /// → issue → labels → agent_run`.
    #[tokio::test]
    async fn planned_run_assignment_refuses_revoked_writer_without_reserving_run() {
        const KEY: &str = "issue-write-rights-test-key";
        let f = IssueFixture::create().await;
        let bot = crate::user::bots::create_bot(
            &f.db,
            crate::user::service::LdapDirectories {
                encryption_key: KEY,
                transport_policy: &Default::default(),
            },
            f.owner.id,
            "iss-agent-bot",
            None,
        )
        .await
        .expect("create bot");
        crate::agent::profile::save(
            &f.db,
            &crate::auth::encryption::derive_key(KEY),
            &bot,
            crate::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "custom".to_string(),
                image: Some("ghcr.io/acme/agent:1".to_string()),
                command: Some("run-agent".to_string()),
                runner_tags: None,
                model_key: crate::agent::profile::ModelKey::Set("sk-test-0123456789".to_string()),
                timeout_secs: None,
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![f.repo.id],
            },
        )
        .await
        .expect("save bot profile");
        rg_db::ops::repo_collaborator_ops::create(
            &f.db,
            repo_collaborator::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(f.repo.id),
                user_id: Set(bot.id),
                permission: Set("write".to_string()),
                created_at: Set(Utc::now()),
            },
        )
        .await
        .expect("grant bot write access");

        let stub_ci = StubAgentCi;
        let launcher = crate::agent::run::AgentRunLauncher {
            enabled: true,
            limits: crate::agent::run::AgentLimits::default(),
            repo_root: &f.repo_root,
            ci: crate::pull_request::ci::PipelineCi {
                trigger: &stub_ci,
                write_pool: Some(&f.db),
                notifier: None,
                docker_enabled: true,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: Some("jwt-secret"),
                encryption_key: Some(KEY),
                external_url: Some("https://forge.example"),
                storage_limits: Default::default(),
            },
        };

        let existing = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Bot target".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create target issue");

        // 1) `create_issue` with `planned_run`: plan succeeds, then writer is
        // downgraded before entering the write tx → 403 and 0 agent_runs.
        let db = f.db.clone();
        let owner_id = f.owner.id;
        let owner_name = f.owner.username.clone();
        let repo = f.repo.clone();
        let collab_id = f.collab.id;
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revoke_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let owner_name = owner_name.clone();
            let repo = repo.clone();
            let once = Arc::clone(&once);
            Box::pin(async move {
                if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                crate::left_access::lower_permission(
                    &db,
                    owner_id,
                    &owner_name,
                    &repo,
                    collab_id,
                    "read",
                )
                .await
                .expect("downgrade writer");
            })
        });
        let err = BEFORE_ISSUE_CREATE_TX_HOOK
            .scope(
                revoke_hook,
                create_issue(
                    &f.db,
                    f.repo.id,
                    f.writer.id,
                    "Bot create revoked".to_string(),
                    None,
                    Some(vec!["bug".to_string()]),
                    Some(f.milestone_id),
                    Some(bot.id),
                    Some(&launcher),
                ),
            )
            .await
            .expect_err("revoked writer must fail with Forbidden even with planned_run");
        assert!(
            err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden (403), got {err:#}"
        );
        assert_eq!(
            agent_run::Entity::find().all(&f.db).await.unwrap().len(),
            0,
            "refused planned_run create must not reserve an agent run"
        );

        // 2) Restore writer, then revoke between `plan_assignment` and
        // `update_issue`'s write tx → 403, issue stays unassigned, 0 agent_runs.
        let restore_tx = f.db.begin().await.expect("begin restore tx");
        rg_db::ops::repo_collaborator_ops::update_permission_in(
            &restore_tx,
            f.collab.id,
            "write".to_string(),
        )
        .await
        .expect("restore writer write access");
        restore_tx.commit().await.expect("commit restore tx");
        crate::repo::service::invalidate_perm_cache_repo(&f.db, f.repo.id);

        let db = f.db.clone();
        let owner_name = f.owner.username.clone();
        let repo = f.repo.clone();
        let revoke_update_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let owner_name = owner_name.clone();
            let repo = repo.clone();
            Box::pin(async move {
                crate::left_access::lower_permission(
                    &db,
                    owner_id,
                    &owner_name,
                    &repo,
                    collab_id,
                    "read",
                )
                .await
                .expect("downgrade writer");
            })
        });
        let err = BEFORE_ISSUE_UPDATE_TX_HOOK
            .scope(
                revoke_update_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    existing.number,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    Some(Some(bot.id)),
                    Some(Some(f.milestone_id)),
                    Some(f.writer.id),
                    Some(&launcher),
                ),
            )
            .await
            .expect_err("revoked writer must fail update_issue with planned_run");
        assert!(
            err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden (403), got {err:#}"
        );
        assert_eq!(
            agent_run::Entity::find().all(&f.db).await.unwrap().len(),
            0,
            "refused planned_run update must not reserve an agent run"
        );
        let unchanged = get_issue(&f.db, f.repo.id, existing.number).await.unwrap();
        assert_eq!(unchanged.assignee_id, None);
        assert_eq!(unchanged.milestone_id, None);

        // 3) Positive check: owner (with write access) assigns bot with
        // milestone + label → commits issue and reserves 1 agent_run.
        let assigned = update_issue(
            &f.db,
            f.repo.id,
            existing.number,
            None,
            None,
            None,
            Some(vec!["bug".to_string()]),
            Some(Some(bot.id)),
            Some(Some(f.milestone_id)),
            Some(f.owner.id),
            Some(&launcher),
        )
        .await
        .expect("authorized planned_run assignment succeeds");
        assert_eq!(assigned.assignee_id, Some(bot.id));
        assert_eq!(assigned.milestone_id, Some(f.milestone_id));
        assert_eq!(
            agent_run::Entity::find().all(&f.db).await.unwrap().len(),
            1,
            "authorized planned_run assignment must reserve an agent run"
        );
    }

    /// Review #4 (High): if `update_issue` explicitly changes `assignee_id`
    /// while another request concurrently assigns a bot (and starts an active
    /// run) before the write transaction locks the issue, `update_issue` must
    /// refuse with `409 Conflict` and write nothing — never silently overwrite
    /// the bot assignment or orphan its active run. An edit that omits
    /// `assignee_id` must still succeed without disturbing the bot.
    #[tokio::test]
    async fn update_issue_rejects_concurrent_assignee_change_preserving_bot_run() {
        const KEY: &str = "issue-assignee-race-test-key";
        let f = IssueFixture::create().await;
        let bot = crate::user::bots::create_bot(
            &f.db,
            crate::user::service::LdapDirectories {
                encryption_key: KEY,
                transport_policy: &Default::default(),
            },
            f.owner.id,
            "iss-race-bot",
            None,
        )
        .await
        .expect("create bot");
        crate::agent::profile::save(
            &f.db,
            &crate::auth::encryption::derive_key(KEY),
            &bot,
            crate::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "custom".to_string(),
                image: Some("ghcr.io/acme/agent:1".to_string()),
                command: Some("run-agent".to_string()),
                runner_tags: None,
                model_key: crate::agent::profile::ModelKey::Set("sk-test-0123456789".to_string()),
                timeout_secs: None,
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![f.repo.id],
            },
        )
        .await
        .expect("save bot profile");
        rg_db::ops::repo_collaborator_ops::create(
            &f.db,
            repo_collaborator::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(f.repo.id),
                user_id: Set(bot.id),
                permission: Set("write".to_string()),
                created_at: Set(Utc::now()),
            },
        )
        .await
        .expect("grant bot write access");

        let stub_ci = StubAgentCi;
        let launcher = crate::agent::run::AgentRunLauncher {
            enabled: true,
            limits: crate::agent::run::AgentLimits::default(),
            repo_root: &f.repo_root,
            ci: crate::pull_request::ci::PipelineCi {
                trigger: &stub_ci,
                write_pool: Some(&f.db),
                notifier: None,
                docker_enabled: true,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: Some("jwt-secret"),
                encryption_key: Some(KEY),
                external_url: Some("https://forge.example"),
                storage_limits: Default::default(),
            },
        };

        // (a) Unassigned issue: A (`writer`, who cannot cancel owner's bot run)
        // assigns a human and pauses before its write tx. B (`owner`) assigns
        // the bot and reserves an active run. A must get 409 Conflict and leave
        // the bot assignment, title, labels, and active run intact.
        let issue_a = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Bot Race Issue A".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create issue A");

        let db = f.db.clone();
        let repo_id = f.repo.id;
        let repo_root = f.repo_root.clone();
        let owner_id = f.owner.id;
        let bot_id = bot.id;
        let issue_a_num = issue_a.number;
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let assign_bot_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let repo_root = repo_root.clone();
            let once = Arc::clone(&once);
            Box::pin(async move {
                if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let stub = StubAgentCi;
                let hook_launcher = crate::agent::run::AgentRunLauncher {
                    enabled: true,
                    limits: crate::agent::run::AgentLimits::default(),
                    repo_root: &repo_root,
                    ci: crate::pull_request::ci::PipelineCi {
                        trigger: &stub,
                        write_pool: Some(&db),
                        notifier: None,
                        docker_enabled: true,
                        external_runners: false,
                        allow_host_runner: false,
                        jwt_secret: Some("jwt-secret"),
                        encryption_key: Some(KEY),
                        external_url: Some("https://forge.example"),
                        storage_limits: Default::default(),
                    },
                };
                update_issue(
                    &db,
                    repo_id,
                    issue_a_num,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(bot_id)),
                    None,
                    Some(owner_id),
                    Some(&hook_launcher),
                )
                .await
                .expect("concurrent bot assignment succeeds");
            })
        });

        let conflict = BEFORE_ISSUE_UPDATE_TX_HOOK
            .scope(
                assign_bot_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    issue_a.number,
                    Some("Human Overwrite".to_string()),
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    Some(Some(f.writer.id)),
                    None,
                    Some(f.writer.id),
                    Some(&launcher),
                ),
            )
            .await
            .expect_err("explicit assignee edit must return 409 when assignee changed");
        assert!(
            conflict.downcast_ref::<crate::error::Conflict>().is_some(),
            "expected Conflict (409), got {conflict:#}"
        );
        let reloaded_a = get_issue(&f.db, f.repo.id, issue_a.number).await.unwrap();
        assert_eq!(reloaded_a.assignee_id, Some(bot.id));
        assert_eq!(reloaded_a.title, "Bot Race Issue A");
        assert!(
            issue_label_ops::get_label_names_by_issue_ids(&f.db, &[issue_a.id])
                .await
                .unwrap()
                .remove(&issue_a.id)
                .unwrap_or_default()
                .is_empty(),
            "409 conflict must not write labels either"
        );
        let active_a = rg_db::ops::agent_run_ops::active_runs_of_issue(&f.db, issue_a.id)
            .await
            .unwrap();
        assert_eq!(
            active_a.len(),
            1,
            "bot's active run on issue A must remain running"
        );

        // (b) Reverse race: issue starts assigned to bot; A sends an explicit
        // `assignee_id: Some(Some(bot))` (planning no run because it looked
        // unchanged), while B unassigns the bot before A enters the tx. A must
        // get 409 instead of silently re-assigning the bot without a run plan.
        let issue_b = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Bot Race Issue B".to_string(),
            None,
            None,
            None,
            Some(bot.id),
            None,
        )
        .await
        .expect("create issue B assigned to bot");
        let db = f.db.clone();
        let issue_b_num = issue_b.number;
        let once_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unassign_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let once = Arc::clone(&once_b);
            Box::pin(async move {
                if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                update_issue(
                    &db,
                    repo_id,
                    issue_b_num,
                    None,
                    None,
                    None,
                    None,
                    Some(None),
                    None,
                    Some(owner_id),
                    None,
                )
                .await
                .expect("concurrent unassign succeeds");
            })
        });
        let conflict_b = BEFORE_ISSUE_UPDATE_TX_HOOK
            .scope(
                unassign_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    issue_b.number,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(bot.id)),
                    None,
                    Some(f.writer.id),
                    Some(&launcher),
                ),
            )
            .await
            .expect_err("explicit assignee edit must return 409 on reverse race too");
        assert!(
            conflict_b
                .downcast_ref::<crate::error::Conflict>()
                .is_some(),
            "expected Conflict (409), got {conflict_b:#}"
        );
        assert_eq!(
            get_issue(&f.db, f.repo.id, issue_b.number)
                .await
                .unwrap()
                .assignee_id,
            None
        );

        // (c) Edit WITHOUT `assignee_id` (`None`) must NOT fail when another
        // request concurrently assigns the bot before the write transaction.
        // First end issue A's active run so the bot can start a fresh one on C.
        crate::agent::run::end_run_in(&f.db, active_a[0].id, "cancelled", "test cleanup")
            .await
            .expect("end run on issue A");

        let issue_c = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "No Assignee Field Issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create issue C");

        let db = f.db.clone();
        let repo_root = f.repo_root.clone();
        let issue_c_num = issue_c.number;
        let once_c = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let assign_bot_c_hook: IssueTestHook = Arc::new(move || {
            let db = db.clone();
            let repo_root = repo_root.clone();
            let once = Arc::clone(&once_c);
            Box::pin(async move {
                if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let stub = StubAgentCi;
                let hook_launcher = crate::agent::run::AgentRunLauncher {
                    enabled: true,
                    limits: crate::agent::run::AgentLimits::default(),
                    repo_root: &repo_root,
                    ci: crate::pull_request::ci::PipelineCi {
                        trigger: &stub,
                        write_pool: Some(&db),
                        notifier: None,
                        docker_enabled: true,
                        external_runners: false,
                        allow_host_runner: false,
                        jwt_secret: Some("jwt-secret"),
                        encryption_key: Some(KEY),
                        external_url: Some("https://forge.example"),
                        storage_limits: Default::default(),
                    },
                };
                update_issue(
                    &db,
                    repo_id,
                    issue_c_num,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(bot_id)),
                    None,
                    Some(owner_id),
                    Some(&hook_launcher),
                )
                .await
                .expect("concurrent bot assignment on C succeeds");
            })
        });

        let updated_c = BEFORE_ISSUE_UPDATE_TX_HOOK
            .scope(
                assign_bot_c_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    issue_c.number,
                    Some("Title Updated Without Assignee Field".to_string()),
                    None,
                    None,
                    Some(vec!["docs".to_string()]),
                    None,
                    None,
                    Some(f.writer.id),
                    Some(&launcher),
                ),
            )
            .await
            .expect("edit omitting assignee_id must succeed despite concurrent bot assignment");
        assert_eq!(updated_c.title, "Title Updated Without Assignee Field");
        assert_eq!(updated_c.assignee_id, Some(bot.id));
        assert_eq!(
            issue_label_ops::get_label_names_by_issue_ids(&f.db, &[issue_c.id])
                .await
                .unwrap()
                .remove(&issue_c.id)
                .unwrap_or_default(),
            vec!["docs".to_string()]
        );
        let active_c = rg_db::ops::agent_run_ops::active_runs_of_issue(&f.db, issue_c.id)
            .await
            .unwrap();
        assert_eq!(
            active_c.len(),
            1,
            "bot's active run on issue C must remain running"
        );
    }

    /// card_348681d33a7d: `update_issue` post-commit webhooks (`issue.edited`,
    /// `issue.labeled`, `issue.assigned`, `issue.closed`) must use the exact
    /// committed snapshot from the write transaction even if another writer
    /// edits or deletes the issue immediately after `COMMIT`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn update_issue_events_use_committed_snapshot_despite_concurrent_delete_or_edit() {
        let f = IssueFixture::create().await;
        let now = Utc::now();
        let hook = webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/issue-snapshot".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("issue.edited,issue.labeled,issue.assigned,issue.closed".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert issue webhook");

        let wait_deliveries = |expected: usize| {
            let db = f.db.clone();
            let hook_id = hook.id;
            async move {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let rows = crate::webhook::service::list_deliveries(&db, hook_id)
                        .await
                        .expect("list deliveries");
                    if rows.len() >= expected {
                        return rows;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "expected {expected} webhook deliveries, got {}",
                        rows.len()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        };

        // 1) Concurrent title overwrite immediately after COMMIT.
        let issue1 = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Original Issue 1".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create issue 1");
        let db_hook = f.db.clone();
        let issue1_id = issue1.id;
        let overwrite_hook: IssueTestHook = Arc::new(move || {
            let db = db_hook.clone();
            Box::pin(async move {
                db.execute_unprepared(&format!(
                    "UPDATE issues SET title = 'Foreign Issue Title' WHERE id = {issue1_id}"
                ))
                .await
                .expect("concurrent issue title overwrite");
            })
        });
        let updated1 = AFTER_ISSUE_UPDATE_COMMIT_HOOK
            .scope(
                overwrite_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    issue1.number,
                    Some("Committed Issue Title".to_string()),
                    None,
                    Some("closed".to_string()),
                    Some(vec!["bug".to_string()]),
                    Some(Some(f.writer.id)),
                    None,
                    Some(f.owner.id),
                    None,
                ),
            )
            .await
            .expect("update_issue succeeds");
        assert_eq!(updated1.title, "Committed Issue Title");
        assert_eq!(updated1.state, "closed");

        let deliveries = wait_deliveries(4).await;
        for event in [
            "issue.edited",
            "issue.labeled",
            "issue.assigned",
            "issue.closed",
        ] {
            let row = deliveries
                .iter()
                .find(|d| d.event == event)
                .unwrap_or_else(|| panic!("missing {event} delivery"));
            let body = row.request_payload.as_deref().unwrap_or("");
            assert!(
                body.contains("Committed Issue Title") && !body.contains("Foreign Issue Title"),
                "{event} must carry committed snapshot title, got: {body}"
            );
        }

        // 2) Concurrent issue deletion immediately after COMMIT.
        let issue2 = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Original Issue 2".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create issue 2");
        let db_hook = f.db.clone();
        let repo_id = f.repo.id;
        let issue2_id = issue2.id;
        let delete_hook: IssueTestHook = Arc::new(move || {
            let db = db_hook.clone();
            Box::pin(async move {
                issue_ops::delete_with_attachments(&db, None, repo_id, issue2_id)
                    .await
                    .expect("concurrent issue delete after COMMIT");
            })
        });
        let updated2 = AFTER_ISSUE_UPDATE_COMMIT_HOOK
            .scope(
                delete_hook,
                update_issue(
                    &f.db,
                    f.repo.id,
                    issue2.number,
                    Some("Deleted Issue Snapshot".to_string()),
                    None,
                    Some("closed".to_string()),
                    Some(vec!["docs".to_string()]),
                    None,
                    None,
                    Some(f.owner.id),
                    None,
                ),
            )
            .await
            .expect("update_issue must not fail when issue is deleted after COMMIT");
        assert_eq!(updated2.title, "Deleted Issue Snapshot");
        assert_eq!(updated2.state, "closed");

        let deliveries2 = wait_deliveries(7).await;
        for event in ["issue.edited", "issue.labeled", "issue.closed"] {
            assert!(
                deliveries2.iter().any(|d| d.event == event
                    && d.request_payload
                        .as_deref()
                        .unwrap_or("")
                        .contains("Deleted Issue Snapshot")),
                "{event} must still be delivered after post-COMMIT delete"
            );
        }
    }

    fn write_check_barrier() -> (
        crate::repo::service::AfterWriteCheckHook,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let write_check_done = Arc::new(tokio::sync::Notify::new());
        let allow_proceed = Arc::new(tokio::sync::Notify::new());
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook: crate::repo::service::AfterWriteCheckHook = Arc::new({
            let done = Arc::clone(&write_check_done);
            let proceed = Arc::clone(&allow_proceed);
            let once = Arc::clone(&once);
            move || -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                let done = Arc::clone(&done);
                let proceed = Arc::clone(&proceed);
                let once = Arc::clone(&once);
                Box::pin(async move {
                    if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        done.notify_one();
                        proceed.notified().await;
                    }
                })
            }
        });
        (hook, write_check_done, allow_proceed)
    }

    /// Server-database proof for `card_35abacde86c4` on PostgreSQL, MySQL 8.4,
    /// and MariaDB (no `sleep` barriers):
    /// 1. Concurrent collaborator write revocation serializes with
    ///    `update_issue` / `create_issue` management fields and returns 403.
    /// 2. Under InnoDB REPEATABLE READ, a direct `write` collaborator's plain
    ///    permission `SELECT` does not cause stale reads in `hold_milestone`
    ///    or `issue_label_ops::get_label_ids_for_update`.
    /// 3. Holding `lock_repository` does NOT block plain `create_issue`
    ///    (without management fields), `add_comment`, or an author's plain
    ///    title/body edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
    async fn server_issue_write_rights_and_lock_isolation() {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
        let f = IssueFixture::connect_server().await;

        let base_issue = create_issue(
            &f.db,
            f.repo.id,
            f.writer.id,
            "Server issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create base issue as writer");

        // ── 1) Plain create, comment, and author title/body edit do NOT lock repo ──
        let hold_repo = f.db.begin().await.expect("begin repo lock holder");
        rg_db::ops::administration_ops::lock_repository(&hold_repo, f.repo.id)
            .await
            .expect("hold repository row lock");

        let plain_created = tokio::time::timeout(
            TIMEOUT,
            create_issue(
                &f.db,
                f.repo.id,
                f.writer.id,
                "Plain while repo locked".to_string(),
                None,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("plain create_issue must not wait on lock_repository")
        .expect("plain create_issue succeeds");
        assert_eq!(plain_created.title, "Plain while repo locked");

        let comment = tokio::time::timeout(
            TIMEOUT,
            add_comment(
                &f.db,
                f.repo.id,
                base_issue.number,
                f.writer.id,
                "Comment while repo locked".to_string(),
            ),
        )
        .await
        .expect("add_comment must not wait on lock_repository")
        .expect("add_comment succeeds");
        assert_eq!(comment.body, "Comment while repo locked");

        let author_edit = tokio::time::timeout(
            TIMEOUT,
            update_issue(
                &f.db,
                f.repo.id,
                base_issue.number,
                Some("Author edit while repo locked".to_string()),
                Some("Body".to_string()),
                None,
                None,
                None,
                None,
                Some(f.writer.id),
                None,
            ),
        )
        .await
        .expect("author title/body edit must not wait on lock_repository")
        .expect("author title/body edit succeeds");
        assert_eq!(author_edit.title, "Author edit while repo locked");

        hold_repo.rollback().await.expect("release repo lock");

        // ── 2) Direct `write` collaborator barrier: deleted milestone → 404 ──
        let gone_ms = rg_db::ops::milestone_ops::create(
            &f.db,
            milestone::ActiveModel {
                repo_id: Set(f.repo.id),
                title: Set("gone-ms".to_string()),
                state: Set("open".to_string()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            },
        )
        .await
        .expect("create ephemeral milestone")
        .id;
        let ahead = f.db.begin().await.expect("begin milestone delete");
        milestone::Entity::delete_by_id(gone_ms)
            .exec(&ahead)
            .await
            .expect("delete milestone uncommitted");

        let (hook, done, proceed) = write_check_barrier();
        let (db, repo_id, number, writer_id) =
            (f.db.clone(), f.repo.id, base_issue.number, f.writer.id);
        let putting = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_issue(
                    &db,
                    repo_id,
                    number,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(gone_ms)),
                    Some(writer_id),
                    None,
                )
                .await
            },
        ));
        tokio::time::timeout(TIMEOUT, done.notified())
            .await
            .expect("update_issue must finish collaborator write check before delete commits");
        ahead.commit().await.expect("commit milestone deletion");
        proceed.notify_one();

        let refused = putting
            .await
            .expect("join update_issue")
            .expect_err("deleted milestone must be refused");
        assert!(
            refused.is::<crate::error::NotFound>(),
            "expected NotFound (404), got {refused:#}"
        );

        // ── 3) Direct `write` collaborator barrier: concurrent bug add/remove ──
        let now = Utc::now();
        let label_hook = webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/srv-issue-labeled".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("issue.labeled".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert issue.labeled webhook");

        // (a) Competitor adds `bug` while collaborator opens snapshot before tx_a commits.
        let tx_a = f.db.begin().await.expect("begin tx_a");
        issue_ops::lock_issue(&tx_a, base_issue.id)
            .await
            .expect("lock issue in tx_a");
        issue_label_ops::set_labels(&tx_a, base_issue.id, vec![f.bug_id])
            .await
            .expect("tx_a adds bug");

        let (hook, done, proceed) = write_check_barrier();
        let (db, repo_id, number, writer_id) =
            (f.db.clone(), f.repo.id, base_issue.number, f.writer.id);
        let task_b = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_issue(
                    &db,
                    repo_id,
                    number,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    None,
                    None,
                    Some(writer_id),
                    None,
                )
                .await
            },
        ));
        tokio::time::timeout(TIMEOUT, done.notified())
            .await
            .expect("interleaving (a): finish write check before tx_a commits");
        tx_a.commit().await.expect("commit tx_a");
        proceed.notify_one();
        task_b.await.expect("join B").expect("interleaving (a) ok");

        // (b) Competitor removes `bug` while collaborator opens snapshot before tx_a2 commits.
        let tx_a2 = f.db.begin().await.expect("begin tx_a2");
        issue_ops::lock_issue(&tx_a2, base_issue.id)
            .await
            .expect("lock issue in tx_a2");
        issue_label_ops::set_labels(&tx_a2, base_issue.id, vec![])
            .await
            .expect("tx_a2 removes bug");

        let (hook, done, proceed) = write_check_barrier();
        let (db, repo_id, number, writer_id) =
            (f.db.clone(), f.repo.id, base_issue.number, f.writer.id);
        let task_b2 = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_issue(
                    &db,
                    repo_id,
                    number,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    None,
                    None,
                    Some(writer_id),
                    None,
                )
                .await
            },
        ));
        tokio::time::timeout(TIMEOUT, done.notified())
            .await
            .expect("interleaving (b): finish write check before tx_a2 commits");
        tx_a2.commit().await.expect("commit tx_a2");
        proceed.notify_one();
        task_b2
            .await
            .expect("join B2")
            .expect("interleaving (b) ok");

        // Wait for delivery of interleaving (b) and verify ONLY 1 delivery total
        // (interleaving (a) saw `bug` already present and emitted nothing).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let deliveries = loop {
            let rows = crate::webhook::service::list_deliveries(&f.db, label_hook.id)
                .await
                .expect("list deliveries");
            if !rows.is_empty() {
                break rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "interleaving (b) must emit issue.labeled webhook for bug"
            );
            tokio::task::yield_now().await;
        };
        assert_eq!(
            deliveries.len(),
            1,
            "interleaving (a) must emit 0 deliveries and (b) must emit 1, got: {deliveries:?}"
        );
        let payload: serde_json::Value =
            serde_json::from_str(deliveries[0].request_payload.as_deref().unwrap()).unwrap();
        assert_eq!(payload["label_ids"], serde_json::json!([f.bug_id]));

        // ── 3b) Direct `write` collaborator labels-only edit after concurrent
        // author title edit in the same second (InnoDB REPEATABLE READ):
        // `snapshot` must use locking read so the returned issue and the
        // `issue.labeled` webhook carry the fresh title, not the stale one. ──
        let title_issue = create_issue(
            &f.db,
            f.repo.id,
            f.owner.id,
            "Stale Issue Title Before Race".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create owner-authored issue for title race");
        let fresh_title = "Fresh Author Issue Title In Same Second";
        let mut same_second_checked = false;
        let mut last_labeled = None;
        for attempt in 0..3 {
            // Align start to the first ~300ms of a second so writer's
            // `assigned_at` and author's `updated_at` land on the same
            // `TIMESTAMP` second on MySQL/MariaDB.
            let subsec_ms = Utc::now().timestamp_subsec_millis();
            if subsec_ms > 300 {
                tokio::time::sleep(std::time::Duration::from_millis((1050 - subsec_ms) as u64))
                    .await;
            }
            if attempt > 0 {
                // Reset title and clear labels before retry.
                update_issue(
                    &f.db,
                    f.repo.id,
                    title_issue.number,
                    Some("Stale Issue Title Before Race".to_string()),
                    None,
                    None,
                    Some(vec![]),
                    None,
                    None,
                    Some(f.owner.id),
                    None,
                )
                .await
                .expect("reset issue before retry");
            }
            let start_sec = Utc::now().timestamp();
            let (hook, done, proceed) = write_check_barrier();
            let (db, repo_id, number, writer_id) =
                (f.db.clone(), f.repo.id, title_issue.number, f.writer.id);
            let labeling = tokio::spawn(crate::repo::service::with_after_write_check_hook(
                hook,
                async move {
                    update_issue(
                        &db,
                        repo_id,
                        number,
                        None,
                        None,
                        None,
                        Some(vec!["docs".to_string()]),
                        None,
                        None,
                        Some(writer_id),
                        None,
                    )
                    .await
                },
            ));
            tokio::time::timeout(TIMEOUT, done.notified())
                .await
                .expect("collaborator must finish write check before author renames issue");
            // Author edits only the title: no `lock_repository`, commits while
            // collaborator holds repo lock with its REPEATABLE READ snapshot open.
            let author_updated = update_issue(
                &f.db,
                f.repo.id,
                title_issue.number,
                Some(fresh_title.to_string()),
                None,
                None,
                None,
                None,
                None,
                Some(f.owner.id),
                None,
            )
            .await
            .expect("author title edit commits while collaborator waits");
            proceed.notify_one();
            let labeled = labeling
                .await
                .expect("join labeling")
                .expect("labels-only update succeeds");
            last_labeled = Some(labeled);
            if author_updated.updated_at.timestamp() == start_sec {
                same_second_checked = true;
                break;
            }
        }
        assert!(
            same_second_checked,
            "author title edit and collaborator label edit must share the same TIMESTAMP second"
        );
        let labeled = last_labeled.expect("labeled issue");
        assert_eq!(
            labeled.title, fresh_title,
            "returned issue snapshot must carry the concurrent author's title"
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let title_delivery = loop {
            let rows = crate::webhook::service::list_deliveries(&f.db, label_hook.id)
                .await
                .expect("list deliveries for title race");
            if let Some(found) = rows.into_iter().find(|d| {
                d.request_payload
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .is_some_and(|v| v["issue"]["id"] == title_issue.id)
            }) {
                break found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected issue.labeled webhook delivery for title_issue"
            );
            tokio::task::yield_now().await;
        };
        let title_payload: serde_json::Value =
            serde_json::from_str(title_delivery.request_payload.as_deref().unwrap()).unwrap();
        assert_eq!(
            title_payload["issue"]["title"], fresh_title,
            "issue.labeled webhook must carry the fresh title committed before lock_issue, not the stale REPEATABLE READ title"
        );
        assert_eq!(title_payload["label_ids"], serde_json::json!([f.docs_id]));

        // ── 4) Concurrent write-permission revocation serializes under repo lock ──
        let revoke_tx = f.db.begin().await.expect("begin revoke tx");
        rg_db::ops::administration_ops::lock_repository(&revoke_tx, f.repo.id)
            .await
            .expect("lock repo in revoke_tx");
        rg_db::ops::administration_ops::lock_grant(&revoke_tx, f.repo.id, f.writer.id)
            .await
            .expect("lock grant in revoke_tx");
        rg_db::ops::repo_collaborator_ops::update_permission_in(
            &revoke_tx,
            f.collab.id,
            "read".to_string(),
        )
        .await
        .expect("lower permission to read uncommitted");

        let upd_at_tx = Arc::new(tokio::sync::Notify::new());
        let upd_hook: IssueTestHook = Arc::new({
            let n = Arc::clone(&upd_at_tx);
            move || {
                let n = Arc::clone(&n);
                Box::pin(async move {
                    n.notify_one();
                })
            }
        });
        let crt_at_tx = Arc::new(tokio::sync::Notify::new());
        let crt_hook: IssueTestHook = Arc::new({
            let n = Arc::clone(&crt_at_tx);
            move || {
                let n = Arc::clone(&n);
                Box::pin(async move {
                    n.notify_one();
                })
            }
        });

        let (db, repo_id, number, writer_id, ms_id) = (
            f.db.clone(),
            f.repo.id,
            base_issue.number,
            f.writer.id,
            f.milestone_id,
        );
        let racing_update = tokio::spawn(BEFORE_ISSUE_UPDATE_TX_HOOK.scope(upd_hook, async move {
            update_issue(
                &db,
                repo_id,
                number,
                None,
                None,
                None,
                Some(vec!["docs".to_string()]),
                None,
                Some(Some(ms_id)),
                Some(writer_id),
                None,
            )
            .await
        }));
        let (db2, repo_id2, writer_id2, owner_id2) =
            (f.db.clone(), f.repo.id, f.writer.id, f.owner.id);
        let racing_create = tokio::spawn(BEFORE_ISSUE_CREATE_TX_HOOK.scope(crt_hook, async move {
            create_issue(
                &db2,
                repo_id2,
                writer_id2,
                "Revoked server create".to_string(),
                None,
                Some(vec!["docs".to_string()]),
                None,
                Some(owner_id2),
                None,
            )
            .await
        }));
        // Prove both racing calls finished their pre-transaction reads while
        // `writer` still appeared to have write access, before `revoke_tx` commits.
        tokio::time::timeout(TIMEOUT, upd_at_tx.notified())
            .await
            .expect("racing_update must reach tx boundary before revoke commits");
        tokio::time::timeout(TIMEOUT, crt_at_tx.notified())
            .await
            .expect("racing_create must reach tx boundary before revoke commits");
        revoke_tx.commit().await.expect("commit revocation");

        let upd_err = racing_update
            .await
            .expect("join racing_update")
            .expect_err("revoked update_issue must fail with Forbidden");
        assert!(
            upd_err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden, got {upd_err:#}"
        );
        let crt_err = racing_create
            .await
            .expect("join racing_create")
            .expect_err("revoked create_issue must fail with Forbidden");
        assert!(
            crt_err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden, got {crt_err:#}"
        );
        assert_eq!(
            issue_label_ops::get_label_names_by_issue_ids(&f.db, &[base_issue.id])
                .await
                .unwrap()
                .remove(&base_issue.id)
                .unwrap_or_default(),
            vec!["bug".to_string()],
            "revoked update must preserve existing bug label"
        );
    }
}
