//! Issue service — business logic for Issue CRUD, labels, milestones, comments.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, Set,
    TransactionTrait,
};

use crate::db::DbPools;
use crate::db_retry::{classify, classify_anyhow};
use rg_db::entities::issue::{self, Model as Issue};
use rg_db::entities::issue_comment::{self, Model as Comment};
use rg_db::ops::{issue_comment_ops, issue_label_ops, issue_ops};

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

    // Resolved before anything is written: an unknown name is the caller's
    // mistake and must not leave a half-labelled issue behind. The junction is
    // the only stored owner; response views read the names back through it.
    let label_ids = match labels.as_deref() {
        Some(names) => Some(crate::label::service::resolve_label_ids(db, repo_id, names).await?),
        None => None,
    };

    let mut agent_plan = match (agent_runs, assignee_id) {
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

    // FTS sync is handled by database triggers created in the migration chain.
    let (issue, reservation) =
        insert_with_repo_number_gated(db, repo_id, model, label_ids, planned_run, now, |_| {
            std::future::ready(())
        })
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
    let (issue, _) =
        insert_with_repo_number_gated(db, repo_id, model, label_ids, None, Utc::now(), |_| {
            std::future::ready(())
        })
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
async fn insert_with_repo_number_gated<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    model: issue::ActiveModel,
    label_ids: Option<Vec<i64>>,
    mut planned_run: Option<(
        &mut crate::agent::run::PlannedNewIssue,
        &crate::agent::run::AgentRunLauncher<'_>,
    )>,
    assigned_at: chrono::DateTime<Utc>,
    after_allocate: F,
) -> Result<(Issue, Option<crate::agent::run::Reservation>)>
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut budget = rg_db::contention::ContentionBudget::for_request_write();

    loop {
        let attempt = budget.begin_attempt();

        let txn = match db.begin().await {
            Ok(txn) => txn,
            Err(error) if budget.may_retry() && classify(&error).is_worthwhile() => {
                classify(&error).wait(attempt).await;
                continue;
            }
            Err(error) => return Err(error).context("db: begin issue create transaction"),
        };

        let numbered: Result<Issue> = async {
            // Same order as an edit: profile, repository, milestone, issue.
            if let Some((plan, _)) = &planned_run {
                plan.planned.hold_profile(&txn).await?;
                rg_db::ops::administration_ops::lock_repository(&txn, repo_id).await?;
            }
            hold_milestone(&txn, model.milestone_id.try_as_ref().copied().flatten()).await?;
            let number = issue_ops::next_number(&txn, repo_id).await?;
            after_allocate(attempt).await;
            let mut candidate = model.clone();
            candidate.number = Set(number);
            candidate.insert(&txn).await.context("db: create issue")
        }
        .await;

        let issue = match numbered {
            Ok(issue) => issue,
            Err(error) => {
                // The refused insert leaves this transaction unusable on
                // PostgreSQL, so the retry has to start a fresh one.
                let retry = classify_anyhow(&error);
                if let Err(rollback_error) = txn.rollback().await {
                    return Err(error).context(format!(
                        "issue create failed and its transaction could not be rolled back: \
                         {rollback_error}"
                    ));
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

        // The issue and its canonical junction rows commit together.
        if let Some(ids) = label_ids.clone() {
            if let Err(error) = issue_label_ops::set_labels(&txn, issue.id, ids).await {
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
    let edited = title.as_ref().is_some_and(|value| value != &existing.title)
        || body
            .as_ref()
            .is_some_and(|value| Some(value.as_str()) != existing.body.as_deref());

    // Convert to ActiveModel — all non-PK fields become Unchanged; we Set() only changed fields.
    let mut active: issue::ActiveModel = existing.into();

    if let Some(t) = title {
        active.title = Set(t);
    }
    if let Some(b) = body {
        active.body = Set(Some(b));
    }
    if let Some(ref s) = state {
        if s != "open" && s != "closed" {
            return Err(crate::error::invalid_request(format!(
                "invalid issue state: {s}, must be open or closed"
            )));
        }
    }
    // Resolved before the update statement, and applied inside the same
    // transaction as it — see `create_issue`. An unknown name refuses the whole
    // edit instead of quietly narrowing it.
    let mut label_ids: Option<Vec<i64>> = None;
    if let Some(l) = labels {
        label_ids = Some(crate::label::service::resolve_label_ids(db, issue_repo_id, &l).await?);
    }
    let added_label_ids = if let Some(ref next_ids) = label_ids {
        let previous = issue_label_ops::get_label_ids(db, issue_id).await?;
        next_ids
            .iter()
            .copied()
            .filter(|id| !previous.contains(id))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if let Some(a) = assignee_id {
        active.assignee_id = Set(a);
    }
    if let Some(m) = milestone_id {
        active.milestone_id = Set(m);
    }

    let assigned_at = Utc::now();
    active.updated_at = Set(assigned_at);
    let trigger_key = new_assignee
        .map(|bot| crate::agent::run::assignment_trigger_key(issue_id, bot, assigned_at));

    // The label junction is replaced by delete-then-insert on `issue_id`. On
    // MySQL two edits of neighbouring issues take next-key locks on that index
    // and the insert intentions of each wait on the other: one of them is
    // chosen as a deadlock victim (1213) — the same gap pattern the backup
    // codes had (card_d71c4875993c). A correct edit must not answer 5xx for
    // it, so the whole transaction is retried (card_a673a3823085).
    let state = state.as_deref();
    let (updated, state_changed, agent_plan, reservation, ended_runs) =
        rg_db::contention::retry_transaction("update an issue", || {
            let mut agent_plan = agent_plan.clone();
            let active = active.clone();
            let label_ids = label_ids.clone();
            let trigger_key = trigger_key.clone();
            let stopped_runs = &stopped_runs;
            async move {
                let txn = db.begin().await.context("db: begin transaction")?;
                let written: Result<_> = async {
                    // A run of an agent names the repository. Taken after the issue, it
                    // would meet the deletion of that issue coming the other way. An
                    // answer to an agent's question starts a run while the issue is open
                    // and the agent's, and a run may be ending with one: both hold the
                    // repository and then the issue, and so does what ends either.
                    let planned_run = match (&mut agent_plan, agent_runs) {
                        (Some(crate::agent::run::AssignmentPlan::Start(plan)), Some(launcher)) => {
                            plan.hold_profile(&txn).await?;
                            Some((plan, launcher))
                        }
                        _ => None,
                    };
                    let hold_issue =
                        planned_run.is_some() || unassigned.is_some() || state.is_some();
                    if hold_issue {
                        rg_db::ops::administration_ops::lock_repository(&txn, issue_repo_id)
                            .await?;
                    }
                    // Deletion holds the milestone before clearing it from its issues.
                    hold_milestone(&txn, milestone_id.flatten()).await?;
                    if hold_issue {
                        issue_ops::lock_issue(&txn, issue_id).await?;
                    }
                    // Not by what was read above: the merge of a pull request may
                    // have closed it since, and one close is told of once.
                    let state_changed = match state {
                        Some(state) => issue_ops::set_state(&txn, issue_id, state).await?,
                        None => false,
                    };
                    let updated = active.update(&txn).await.context("db: update issue")?;
                    if let Some(ids) = label_ids {
                        issue_label_ops::set_labels(&txn, issue_id, ids).await?;
                    }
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
                    Ok((updated, state_changed, agent_plan, reservation, ended))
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
        .await?;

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
        .filter(|id| Some(*id) != previous_assignee)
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
            issue_model(repo_id, user_id, "first"),
            None,
            None,
            Utc::now(),
            gate(same_read.clone()),
        );
        let second = insert_with_repo_number_gated(
            &db,
            repo_id,
            issue_model(repo_id, user_id, "second"),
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
            issue_model(repo_id, user_id, "mine"),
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
