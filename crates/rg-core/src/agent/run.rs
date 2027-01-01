//! Starting an agent run when a person assigns an issue to a bot, and ending
//! one (ADR-0001 D1, D3, D6, D9; card_b6a1860baf04, card_b391e92474a0).
//!
//! An assignment is a request from whoever made it, and the bot's model key is
//! its owner's. So a run starts only when every check of D6 holds, and every
//! one of them is asked here, in the core, whatever door the assignment came
//! through — the HTTP route already requires write access, but a check that
//! lives only there is a check the next caller of `update_issue` does not
//! make:
//!
//! 1. the instance allows agents at all (`[agents] enabled`);
//! 2. a **person** assigned it — not a bot, not a token issued for a run;
//! 3. that person may write to the repository;
//! 4. the bot has an agent profile, and it is switched on;
//! 5. the profile lists this repository (the owner's consent to spend the key
//!    here, since a repository admin can add anybody's bot as a collaborator);
//! 6. the bot itself may write to the repository;
//! 7. the instance can run it: in Docker (D2), with an image and a command;
//! 8. the bot has no other active run here, and a run left today (D9).
//!
//! **A start is never lost and never doubled.** The checks are read before
//! the assignment is written ([`plan_assignment`]); the run itself is written
//! by [`reserve`] *in the assignment's own transaction*, together with the
//! day's allowance it takes. So:
//!
//! - an assignment that committed has its run, or the refusal that says why;
//!   a fault after the commit can delay the run's pipeline, never lose it —
//!   [`recover`] queues every active run whose attempt no pipeline carries;
//! - two assignments racing for the bot's one active slot in a repository, or
//!   for its last run of the day, are decided by the unique index and the
//!   conditional allowance update, not by a check both of them passed;
//! - the attempt names its pipeline in the pipeline's own transaction, so a
//!   second enqueue of one attempt cannot run the agent twice;
//! - the trigger key is unique: the same assignment written twice is one run.
//!
//! Sending the assignee an issue already has is no assignment: the issue page
//! sends it with every milestone change, so it starts, refuses and ends
//! nothing. A bot busy with another issue in the repository refuses.
//!
//! A refusal is said, not swallowed: the bot comments on the issue with the
//! reason and `agent.run_refused` goes to the audit log. A bot with no profile
//! says so too — unless the instance has agents switched off, in which case an
//! assignment is what it always was.
//!
//! **Ending** goes through [`end_run_in`]: the one conditional transition out
//! of `active`, which also finishes the attempts and deletes their tokens in
//! the same statement batch, so of two enders only one does anything.
//! Unassigning the issue, switching the profile off and taking the repository
//! off it end the run as `cancelled`.

use std::path::Path;

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, TransactionTrait,
};

use rg_db::entities::{agent_run, agent_run_attempt, issue, pull_request, user};

use super::profile::{self, Preset, SavedProfile};
use crate::db::DbPools;

/// The MCP tools a run's token may call (ADR-0001 D3): reading the repository,
/// its issues, pull requests and CI, writing files, opening a pull request and
/// commenting. Deliberately absent: merging, approving a review, editing or
/// labelling issues, filing new ones, requesting reviewers, and retrying or
/// cancelling pipelines. A run on an issue has one more, and a round of review one
/// less, see [`tools_of`].
///
/// Global `search` is absent too: it answers from every repository the account
/// can see, so a token confined to one repository is refused its route anyway
/// (`rg_http::agent_scope`), and listing it only handed the agent a tool that
/// always fails (card_f913f12a2bce). `ai_search_code` searches this
/// repository's code.
pub const RUN_MCP_TOOLS: &[&str] = &[
    "read_file",
    "read_dir",
    "get_issue",
    "list_issue_comments",
    "get_pr",
    "get_pr_diff",
    "list_reviews",
    "list_review_comments",
    "ai_repo_summary",
    "ai_list_issues",
    "ai_list_prs",
    "ai_repo_tree",
    "ai_search_code",
    "list_pipelines",
    "get_pipeline",
    "get_ci_job",
    "get_commit_status",
    "write_file",
    CREATE_PR_TOOL,
    "comment_issue",
    "create_review_comment",
    "apply_suggestion",
];

/// The tool a run on an issue ends with a question by (`super::question`). A round of
/// review has none: it answers on its pull request.
pub const ASK_QUESTION_TOOL: &str = "ask_question";

/// The tool a run on an issue opens its pull request with. A round of review has one.
const CREATE_PR_TOOL: &str = "create_pr";

/// The tool a run may call only when its bot's live agent profile enables
/// `can_create_issues` (card_ea30e1eef818). Checked against the live profile on
/// every `tools/list`, `tools/call`, and REST issue creation rather than frozen
/// on the token at run start.
pub const CREATE_ISSUE_TOOL: &str = "create_issue";

/// Whether an agent run attempt may currently use `create_issue` according to
/// the live run state and live bot profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCreateIssueAccess {
    Allowed,
    ProfileDisallows,
    RunEnded,
}

/// Evaluate whether `attempt_id` may currently create issues against the live
/// run, attempt, and bot profile rows.
pub async fn check_run_create_issue_access(
    db: &DatabaseConnection,
    attempt_id: i64,
) -> Result<RunCreateIssueAccess> {
    let Some((attempt, run)) =
        rg_db::ops::agent_run_ops::find_attempt_and_run(db, attempt_id).await?
    else {
        return Ok(RunCreateIssueAccess::RunEnded);
    };
    if run.active != Some(true) || attempt.finished_at.is_some() {
        return Ok(RunCreateIssueAccess::RunEnded);
    }
    let latest = rg_db::ops::agent_run_ops::attempts_of_run(db, run.id)
        .await?
        .into_iter()
        .last();
    if !latest.is_some_and(|last| last.id == attempt_id && last.finished_at.is_none()) {
        return Ok(RunCreateIssueAccess::RunEnded);
    }
    let Some(profile) = rg_db::ops::agent_profile_ops::find_by_bot(db, run.bot_id).await? else {
        return Ok(RunCreateIssueAccess::ProfileDisallows);
    };
    if !profile.enabled || !profile.can_create_issues {
        return Ok(RunCreateIssueAccess::ProfileDisallows);
    }
    if !rg_db::ops::agent_profile_ops::allows_repository(db, run.bot_id, run.repository_id).await? {
        return Ok(RunCreateIssueAccess::ProfileDisallows);
    }
    Ok(RunCreateIssueAccess::Allowed)
}

/// Shorthand for `tools/list`: true iff `attempt_id` is currently allowed to
/// create issues.
pub async fn run_may_create_issues(db: &DatabaseConnection, attempt_id: i64) -> Result<bool> {
    Ok(matches!(
        check_run_create_issue_access(db, attempt_id).await?,
        RunCreateIssueAccess::Allowed
    ))
}

/// The MCP tools the token of `run` may call.
pub fn tools_of(run: &agent_run::Model) -> Vec<&'static str> {
    let on_an_issue = run.pull_request_id.is_none();
    RUN_MCP_TOOLS
        .iter()
        .copied()
        .filter(|tool| on_an_issue || *tool != CREATE_PR_TOOL)
        .chain(on_an_issue.then_some(ASK_QUESTION_TOOL))
        .collect()
}

/// How old an active run whose attempt no pipeline carries must be before a
/// [`recover`] tick queues it: long enough that the request which wrote it has
/// had every chance to queue it itself.
pub const UNQUEUED_RUN_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// Why no run may go on where `[agents] enabled` is off: what [`recover`] ends
/// one for, and what a runner that asks for its job is told
/// ([`super::job::job_credentials`]).
pub(super) const SWITCHED_OFF: &str = "agent runs are switched off on this server";

/// The refs every run of `bot` may write under: `refs/heads/agent/<bot>/`.
pub fn branch_prefix(bot: &str) -> String {
    format!("refs/heads/agent/{bot}/")
}

/// Whether `prefix` is one a run of `bot` may be given: the bot's own
/// [`branch_prefix`], or one branch under it (an iteration on its pull request).
pub fn prefix_is_the_bots(bot: &str, prefix: &str) -> bool {
    let own = branch_prefix(bot);
    prefix == own
        || (prefix.len() > own.len() && prefix.starts_with(&own) && !prefix.ends_with('/'))
}

/// The instance's ceilings over every profile (`[agents]`, ADR-0001 D9). A
/// profile may ask for less, never for more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentLimits {
    /// Most runs one bot may start in a UTC day.
    pub max_runs_per_day: i64,
    /// Longest a run may take, in seconds.
    pub max_timeout_secs: i64,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_runs_per_day: profile::MAX_RUNS_PER_DAY,
            max_timeout_secs: profile::MAX_TIMEOUT_SECS,
        }
    }
}

impl AgentLimits {
    pub(super) fn runs_per_day(&self, saved: &SavedProfile) -> i64 {
        saved.profile.max_runs_per_day.min(self.max_runs_per_day)
    }

    pub(super) fn timeout_secs(&self, saved: &SavedProfile) -> i64 {
        saved.profile.timeout_secs.min(self.max_timeout_secs)
    }
}

/// What starting a run needs from the process: the instance switch, its
/// ceilings and the CI wiring the pipeline is created with.
pub struct AgentRunLauncher<'a> {
    /// `[agents] enabled`.
    pub enabled: bool,
    /// `[agents]` ceilings.
    pub limits: AgentLimits,
    pub repo_root: &'a Path,
    pub ci: crate::pull_request::ci::PipelineCi<'a>,
}

/// Why an assignment did not start a run. The code goes to the audit log, the
/// message to the issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: &'static str,
    pub message: String,
}

impl Refusal {
    pub(super) fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// What an assignment to a bot came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignmentOutcome {
    /// The assignee is a person, or agents are off and the bot has no
    /// profile: nothing about this assignment is an agent's business.
    NotAnAgent,
    /// A run was recorded and its pipeline queued.
    Started { run_id: i64, pipeline_id: i64 },
    /// A check said no; the bot has said why on the issue.
    Refused(Refusal),
    /// The run was recorded, but its pipeline could not be created; the run is
    /// ended as failed and the bot has said so on the issue.
    Failed { run_id: i64, reason: String },
    /// The run was recorded, and by the time it was to be queued it had been
    /// cancelled, or another request had queued it. Whoever did that has said
    /// what there is to say.
    NoLongerWaiting { run_id: i64 },
}

/// Who the bot speaks as, and where.
#[derive(Clone, Debug)]
pub struct Speaker {
    pub(super) bot: user::Model,
    pub(super) owner: String,
    pub(super) name: String,
}

/// An assignment every check of D6 let through, waiting for [`reserve`].
#[derive(Clone, Debug)]
pub struct PlannedRun {
    pub(super) speaker: Speaker,
    pub(super) repository_id: i64,
    pub(super) actor_id: i64,
    pub(super) job: RunJob,
    pub(super) commit_sha: String,
    /// The ref the run's pipeline names: the default branch for the first run
    /// of an issue, the pull request's branch for an iteration.
    pub(super) ref_name: String,
    pub(super) runs_per_day: i64,
    /// The task file, written now: what the issue says at the assignment is
    /// what the run works from (`super::trust`).
    pub(super) task: String,
    pub(super) target: RunTarget,
}

impl PlannedRun {
    /// Take this before the repository, just as a profile save does.
    pub(crate) async fn hold_profile(&self, txn: &sea_orm::DatabaseTransaction) -> Result<()> {
        rg_db::ops::agent_profile_ops::hold_for_launch(txn, self.speaker.bot.id).await
    }
}

/// What a run works on.
#[derive(Clone, Debug)]
pub(super) enum RunTarget {
    /// The first run of an issue: it opens a pull request under the bot's
    /// branch prefix.
    Issue,
    /// The run an answer to a question of the bot starts on the same issue
    /// (ADR-0002). It does what the first one was to do.
    Answer {
        question_id: i64,
        comment_id: i64,
        iteration: i64,
    },
    /// An iteration on the bot's pull request (ADR-0001 D11): it pushes to
    /// that one branch.
    PullRequest(Box<IterationTarget>),
}

#[derive(Clone, Debug)]
pub(super) struct IterationTarget {
    pub(super) pull_request: pull_request::Model,
    pub(super) iteration: i64,
    pub(super) review_cursor: chrono::DateTime<Utc>,
}

/// Where the bot says what became of a run: the issue for the first run, the
/// pull request for an iteration — where the person who asked for it reads.
#[derive(Clone, Copy, Debug)]
pub(super) enum Place<'a> {
    Issue(&'a issue::Model),
    PullRequest(&'a pull_request::Model),
}

impl Place<'_> {
    fn number(&self) -> i64 {
        match self {
            Place::Issue(issue) => issue.number,
            Place::PullRequest(pr) => pr.number,
        }
    }

    /// The key the audit details name the place by.
    fn audit_key(&self) -> &'static str {
        match self {
            Place::Issue(_) => "issue",
            Place::PullRequest(_) => "pull_request",
        }
    }
}

/// What the checks read before the assignment is written made of it.
#[derive(Clone, Debug)]
pub enum AssignmentPlan {
    NotAnAgent,
    Refuse {
        speaker: Box<Speaker>,
        actor_id: Option<i64>,
        refusal: Refusal,
    },
    Start(Box<PlannedRun>),
}

impl AssignmentPlan {
    /// The run [`reserve`] is to write, if the checks let one through.
    pub fn planned(&self) -> Option<&PlannedRun> {
        match self {
            AssignmentPlan::Start(planned) => Some(planned),
            _ => None,
        }
    }
}

/// What [`reserve`] wrote in the assignment's transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reservation {
    /// The run and its first attempt, waiting for their pipeline.
    Run { run_id: i64, attempt_id: i64 },
    /// The bot's slot or its day was taken by the time the row was written.
    Refused(Refusal),
}

/// What a run that ended in a transaction still has to do once it commits:
/// say so.
#[derive(Clone, Debug)]
pub struct EndedRun {
    run: agent_run::Model,
    status: &'static str,
    reason: String,
    /// The person who ended it, when one did: a cancel, an unassignment, a
    /// removal from the repository.
    by: Option<i64>,
    /// The pipelines that carried it.
    pipelines: Vec<i64>,
}

/// Read every check of D6 for an assignment of `issue` to `assignee_id` by
/// `actor_id`, before the assignment is written.
///
/// Never fails the assignment: a check that cannot run is logged and treated
/// as nothing to start.
pub async fn plan_assignment(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    issue: &issue::Model,
    assignee_id: i64,
    actor_id: Option<i64>,
) -> AssignmentPlan {
    match try_plan_assignment(db, launcher, issue, assignee_id, actor_id).await {
        Ok(plan) => plan,
        Err(error) => {
            tracing::error!(
                issue_id = issue.id,
                assignee_id,
                error = %format!("{error:#}"),
                "an assignment to a bot could not be checked for an agent run; nothing will start"
            );
            AssignmentPlan::NotAnAgent
        }
    }
}

async fn try_plan_assignment(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    issue: &issue::Model,
    assignee_id: i64,
    actor_id: Option<i64>,
) -> Result<AssignmentPlan> {
    let pools = db.owned();
    let read = pools.read();
    let Some(bot) = rg_db::ops::user_ops::find_by_id(read, assignee_id).await? else {
        return Ok(AssignmentPlan::NotAnAgent);
    };
    if !bot.is_bot() {
        return Ok(AssignmentPlan::NotAnAgent);
    }
    let saved = profile::get(read, &bot).await?;
    if !launcher.enabled && saved.is_none() {
        return Ok(AssignmentPlan::NotAnAgent);
    }
    let repository = rg_db::ops::repo_ops::find_by_id(read, issue.repo_id)
        .await?
        .context("the issue's repository is gone")?;
    let (owner, name) = crate::repo::service::repository_identity(read, repository.id).await?;
    let speaker = Speaker { bot, owner, name };

    let checked = check_launch(
        read,
        launcher,
        &repository,
        &speaker.bot,
        saved.as_ref(),
        actor_id,
    )
    .await?;
    let (job, runs_per_day) = match checked {
        Ok(checked) => checked,
        Err(refusal) => {
            return Ok(AssignmentPlan::Refuse {
                speaker: Box::new(speaker),
                actor_id,
                refusal,
            })
        }
    };
    let actor_id = actor_id.context("a launch that passed its checks has a person behind it")?;
    let create_issues_limit = saved
        .as_ref()
        .filter(|s| s.profile.can_create_issues)
        .map(|s| s.profile.max_issues_per_run);
    let planned = plan_on_issue(
        read,
        launcher,
        IssueLaunch {
            speaker: speaker.clone(),
            repository: &repository,
            issue,
            actor_id,
            job,
            runs_per_day,
            answer: None,
            create_issues_limit,
        },
    )
    .await?;
    Ok(match planned {
        Ok(planned) => AssignmentPlan::Start(Box::new(planned)),
        Err(refusal) => AssignmentPlan::Refuse {
            speaker: Box::new(speaker),
            actor_id: Some(actor_id),
            refusal,
        },
    })
}

/// A run on an issue that [`check_launch`] let through.
pub(super) struct IssueLaunch<'a> {
    pub(super) speaker: Speaker,
    pub(super) repository: &'a rg_db::entities::repository::Model,
    pub(super) issue: &'a issue::Model,
    /// Who asks for it.
    pub(super) actor_id: i64,
    pub(super) job: RunJob,
    pub(super) runs_per_day: i64,
    /// What it goes on from; `None` for an assignment.
    pub(super) answer: Option<Answer<'a>>,
    /// Per-run issue creation limit when `can_create_issues` is enabled.
    pub(super) create_issues_limit: Option<i64>,
}

/// The answer to a question of the bot (`super::question`).
pub(super) struct Answer<'a> {
    pub(super) question: &'a rg_db::entities::agent_run_question::Model,
    pub(super) comment: &'a rg_db::entities::issue_comment::Model,
    /// The questions the run that asked had gone on from itself.
    pub(super) earlier: &'a [rg_db::entities::agent_run_question::Model],
    /// The number of the run.
    pub(super) iteration: i64,
}

/// What [`reserve_in`] writes of `launch`: where the run starts, and its task.
pub(super) async fn plan_on_issue(
    read: &DatabaseConnection,
    launcher: &AgentRunLauncher<'_>,
    launch: IssueLaunch<'_>,
) -> Result<std::result::Result<PlannedRun, Refusal>> {
    let IssueLaunch {
        speaker,
        repository,
        issue,
        actor_id,
        job,
        runs_per_day,
        answer,
        create_issues_limit,
    } = launch;
    // The commit the run starts from: the default branch as it is now, read
    // once and recorded on the run, so the pipeline, the checkout and the task
    // file all say the same thing.
    let default_branch = repository.default_branch.clone();
    let head = {
        let repo_path = repo_path(launcher, &speaker);
        let branch = default_branch.clone();
        crate::blocking::run_blocking_git("read the default branch for an agent run", move || {
            crate::repo::service::try_get_branch_sha(&repo_path, &branch)
        })
        .await?
    };
    let Some(commit_sha) = head else {
        return Ok(Err(Refusal::new(
            "empty_repository",
            format!("I cannot start: the default branch `{default_branch}` has no commits yet."),
        )));
    };
    let requester = rg_db::ops::user_ops::find_by_id(read, actor_id)
        .await?
        .context("who asked for the run passed the checks and is gone")?;
    let task = super::trust::write_task(
        read,
        super::trust::TaskSource {
            repository,
            owner: &speaker.owner,
            name: &speaker.name,
            issue,
            bot: &speaker.bot,
            requester: &requester,
            commit_sha: &commit_sha,
            answer: answer.as_ref(),
            create_issues_limit,
        },
    )
    .await?;
    Ok(Ok(PlannedRun {
        speaker,
        repository_id: repository.id,
        actor_id,
        job,
        commit_sha,
        ref_name: format!("refs/heads/{default_branch}"),
        runs_per_day,
        task,
        target: match answer {
            None => RunTarget::Issue,
            Some(answer) => RunTarget::Answer {
                question_id: answer.question.id,
                comment_id: answer.comment.id,
                iteration: answer.iteration,
            },
        },
    }))
}

/// The key the assignment of `issue_id` to `bot_id`, written at
/// `assigned_at`, names its run by. Unique in `agent_runs`.
pub fn assignment_trigger_key(
    issue_id: i64,
    bot_id: i64,
    assigned_at: chrono::DateTime<Utc>,
) -> String {
    format!(
        "issue_assigned:{issue_id}:{bot_id}:{}",
        assigned_at.timestamp_micros()
    )
}

/// Write the run `planned` describes, and the day's allowance it takes, in
/// `txn` — the transaction that writes the assignment (see the module docs).
///
/// Inside a savepoint: a refusal rolls back what it wrote and leaves `txn`
/// usable, so the assignment commits either way. `Err` is a database failure
/// the caller's transaction should fail (and may retry) with.
pub async fn reserve(
    txn: &sea_orm::DatabaseTransaction,
    planned: &PlannedRun,
    issue_id: i64,
    trigger_key: &str,
) -> Result<Reservation> {
    reserve_in(txn, planned, Some(issue_id), trigger_key).await
}

/// An assignment on a brand-new issue whose row has not been inserted yet, so
/// its number is not known until the creation transaction allocates one.
#[derive(Clone, Debug)]
pub struct PlannedNewIssue {
    pub(crate) planned: PlannedRun,
    repository: rg_db::entities::repository::Model,
    assigner: user::Model,
    create_issues_limit: Option<i64>,
}

/// What the checks read before a new issue is created with an assignee made of it.
#[derive(Clone, Debug)]
pub enum NewIssuePlan {
    NotAnAgent,
    Refuse {
        speaker: Box<Speaker>,
        actor_id: Option<i64>,
        refusal: Refusal,
    },
    Start(Box<PlannedNewIssue>),
}

impl NewIssuePlan {
    /// The run [`reserve_for_new_issue`] is to write once the issue row has its
    /// id and number, if the checks let one through.
    pub fn planned(&self) -> Option<&PlannedNewIssue> {
        match self {
            Self::Start(planned) => Some(planned),
            _ => None,
        }
    }

    /// Hand the plan to [`launch`] once the creation transaction has committed.
    pub fn into_assignment_plan(self) -> AssignmentPlan {
        match self {
            Self::NotAnAgent => AssignmentPlan::NotAnAgent,
            Self::Refuse {
                speaker,
                actor_id,
                refusal,
            } => AssignmentPlan::Refuse {
                speaker,
                actor_id,
                refusal,
            },
            Self::Start(planned) => AssignmentPlan::Start(Box::new(planned.planned)),
        }
    }
}

/// Read every check of D6 for creating a new issue already assigned to
/// `assignee_id` by `actor_id`, before the issue is inserted.
///
/// Same checks as [`plan_assignment`], without reading comments or formatting
/// the task yet: the issue's number is allocated inside the creation
/// transaction, and [`reserve_for_new_issue`] renders the task with that
/// number before writing the run.
pub async fn plan_new_issue_assignment(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    repo_id: i64,
    assignee_id: i64,
    actor_id: Option<i64>,
) -> NewIssuePlan {
    match try_plan_new_issue_assignment(db, launcher, repo_id, assignee_id, actor_id).await {
        Ok(plan) => plan,
        Err(error) => {
            tracing::error!(
                repo_id,
                assignee_id,
                error = %format!("{error:#}"),
                "an assignment to a bot on issue creation could not be checked for an agent run; \
                 nothing will start"
            );
            NewIssuePlan::NotAnAgent
        }
    }
}

async fn try_plan_new_issue_assignment(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    repo_id: i64,
    assignee_id: i64,
    actor_id: Option<i64>,
) -> Result<NewIssuePlan> {
    let pools = db.owned();
    let read = pools.read();
    let Some(bot) = rg_db::ops::user_ops::find_by_id(read, assignee_id).await? else {
        return Ok(NewIssuePlan::NotAnAgent);
    };
    if !bot.is_bot() {
        return Ok(NewIssuePlan::NotAnAgent);
    }
    let saved = profile::get(read, &bot).await?;
    if !launcher.enabled && saved.is_none() {
        return Ok(NewIssuePlan::NotAnAgent);
    }
    let repository = rg_db::ops::repo_ops::find_by_id(read, repo_id)
        .await?
        .context("the issue's repository is gone")?;
    let (owner, name) = crate::repo::service::repository_identity(read, repository.id).await?;
    let speaker = Speaker { bot, owner, name };

    let checked = check_launch(
        read,
        launcher,
        &repository,
        &speaker.bot,
        saved.as_ref(),
        actor_id,
    )
    .await?;
    let (job, runs_per_day) = match checked {
        Ok(checked) => checked,
        Err(refusal) => {
            return Ok(NewIssuePlan::Refuse {
                speaker: Box::new(speaker),
                actor_id,
                refusal,
            })
        }
    };
    let actor_id = actor_id.context("a launch that passed its checks has a person behind it")?;

    let default_branch = repository.default_branch.clone();
    let head = {
        let repo_path = repo_path(launcher, &speaker);
        let branch = default_branch.clone();
        crate::blocking::run_blocking_git("read the default branch for an agent run", move || {
            crate::repo::service::try_get_branch_sha(&repo_path, &branch)
        })
        .await?
    };
    let Some(commit_sha) = head else {
        return Ok(NewIssuePlan::Refuse {
            speaker: Box::new(speaker),
            actor_id: Some(actor_id),
            refusal: Refusal::new(
                "empty_repository",
                format!(
                    "I cannot start: the default branch `{default_branch}` has no commits yet."
                ),
            ),
        });
    };
    let assigner = rg_db::ops::user_ops::find_by_id(read, actor_id)
        .await?
        .context("the assigner passed the checks and is gone")?;
    let create_issues_limit = saved
        .as_ref()
        .filter(|s| s.profile.can_create_issues)
        .map(|s| s.profile.max_issues_per_run);
    let planned = PlannedRun {
        speaker,
        repository_id: repository.id,
        actor_id,
        job,
        commit_sha,
        ref_name: format!("refs/heads/{default_branch}"),
        runs_per_day,
        task: String::new(),
        target: RunTarget::Issue,
    };
    Ok(NewIssuePlan::Start(Box::new(PlannedNewIssue {
        planned,
        repository,
        assigner,
        create_issues_limit,
    })))
}

/// Format the task for a newly inserted `issue` (which has its allocated number
/// and zero comments) and write the run in the creation transaction `txn`.
pub async fn reserve_for_new_issue(
    txn: &sea_orm::DatabaseTransaction,
    planned: &PlannedNewIssue,
    issue: &issue::Model,
    trigger_key: &str,
) -> Result<Reservation> {
    let mut run = planned.planned.clone();
    run.task = super::trust::write_task_without_comments(super::trust::TaskSource {
        repository: &planned.repository,
        owner: &run.speaker.owner,
        name: &run.speaker.name,
        issue,
        bot: &run.speaker.bot,
        requester: &planned.assigner,
        commit_sha: &run.commit_sha,
        answer: None,
        create_issues_limit: planned.create_issues_limit,
    });
    reserve(txn, &run, issue.id, trigger_key).await
}

/// [`reserve`] for a run whose issue is optional: an iteration carries the
/// issue of the run that opened its pull request, which may be gone.
pub(super) async fn reserve_in(
    txn: &sea_orm::DatabaseTransaction,
    planned: &PlannedRun,
    issue_id: Option<i64>,
    trigger_key: &str,
) -> Result<Reservation> {
    let savepoint = txn
        .begin()
        .await
        .context("db: open a savepoint for an agent run")?;
    let written = write_run(&savepoint, planned, issue_id, trigger_key).await;
    match written {
        Ok(Ok(reserved)) => {
            savepoint
                .commit()
                .await
                .context("db: release the agent run savepoint")?;
            Ok(reserved)
        }
        Ok(Err(refused)) => {
            savepoint
                .rollback()
                .await
                .context("db: roll back a refused agent run")?;
            // The same assignment written once already (a retried commit):
            // that run is this one, not a second one.
            if let Some(existing) = agent_run::Entity::find()
                .filter(rg_db::exact::eq(
                    txn.get_database_backend(),
                    agent_run::Column::TriggerKey,
                    trigger_key,
                ))
                .one(txn)
                .await
                .context("db: look up an agent run by its trigger")?
            {
                let attempt = rg_db::ops::agent_run_ops::attempts_of_run(txn, existing.id)
                    .await?
                    .into_iter()
                    .last()
                    .context("an agent run has no attempt")?;
                return Ok(Reservation::Run {
                    run_id: existing.id,
                    attempt_id: attempt.id,
                });
            }
            Ok(refused)
        }
        Err(error) => {
            if let Err(rollback_error) = savepoint.rollback().await {
                tracing::warn!(
                    error = %format!("{rollback_error:#}"),
                    "an agent run savepoint could not be rolled back"
                );
            }
            Err(error)
        }
    }
}

/// `Ok(Err(refusal))` when the slot or the day is taken; the caller rolls the
/// savepoint back.
async fn write_run(
    db: &impl ConnectionTrait,
    planned: &PlannedRun,
    issue_id: Option<i64>,
    trigger_key: &str,
) -> Result<std::result::Result<Reservation, Reservation>> {
    let bot = &planned.speaker.bot;
    let now = Utc::now();
    let day = now.format("%Y-%m-%d").to_string();
    if !rg_db::ops::agent_run_ops::reserve_daily_run(db, bot.id, &day, planned.runs_per_day).await?
    {
        return Ok(Err(Reservation::Refused(day_spent(planned.runs_per_day))));
    }
    let (pull_request_id, iteration, write_ref_prefix, review_cursor) = match &planned.target {
        RunTarget::Issue => (None, 1, branch_prefix(&bot.username), None),
        RunTarget::Answer { iteration, .. } => {
            (None, *iteration, branch_prefix(&bot.username), None)
        }
        RunTarget::PullRequest(target) => (
            Some(target.pull_request.id),
            target.iteration,
            format!("refs/heads/{}", target.pull_request.head_branch),
            Some(target.review_cursor),
        ),
    };
    let (answers_question_id, answer_comment_id) = match &planned.target {
        RunTarget::Answer {
            question_id,
            comment_id,
            ..
        } => (Some(*question_id), Some(*comment_id)),
        _ => (None, None),
    };
    let inserted = agent_run::ActiveModel {
        bot_id: Set(bot.id),
        repository_id: Set(planned.repository_id),
        issue_id: Set(issue_id),
        pull_request_id: Set(pull_request_id),
        iteration: Set(iteration),
        triggered_by: Set(planned.actor_id),
        trigger_key: Set(trigger_key.to_string()),
        status: Set("queued".to_string()),
        active: Set(Some(true)),
        result_pull_request_id: Set(None),
        failure_reason: Set(None),
        write_ref_prefix: Set(Some(write_ref_prefix)),
        commit_sha: Set(Some(planned.commit_sha.clone())),
        task: Set(Some(planned.task.clone())),
        review_cursor: Set(review_cursor),
        answers_question_id: Set(answers_question_id),
        answer_comment_id: Set(answer_comment_id),
        created_at: Set(now),
        finished_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await;
    let run = match inserted {
        Ok(run) => run,
        // The unique `(repository_id, bot_id, active)` index: another run of
        // this bot is live here, whatever the check a moment ago saw. Or the
        // unique trigger key; the caller tells the two apart.
        Err(error) if rg_db::is_unique_violation(&error) => {
            return Ok(Err(Reservation::Refused(already_running())))
        }
        Err(error) => return Err(anyhow::Error::from(error).context("db: record an agent run")),
    };
    let attempt = agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(1),
        pipeline_id: Set(None),
        created_at: Set(now),
        finished_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .context("db: record the first attempt of an agent run")?;
    Ok(Ok(Reservation::Run {
        run_id: run.id,
        attempt_id: attempt.id,
    }))
}

/// Act on an assignment once its transaction committed: queue the run
/// [`reserve`] wrote, or say why there is none.
pub async fn launch(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    issue: &issue::Model,
    plan: AssignmentPlan,
    reservation: Option<Reservation>,
) -> AssignmentOutcome {
    let pools = db.owned();
    match (plan, reservation) {
        (AssignmentPlan::NotAnAgent, _) => AssignmentOutcome::NotAnAgent,
        (
            AssignmentPlan::Refuse {
                speaker,
                actor_id,
                refusal,
            },
            _,
        ) => {
            refuse(&pools, &speaker, Place::Issue(issue), actor_id, &refusal).await;
            AssignmentOutcome::Refused(refusal)
        }
        (AssignmentPlan::Start(planned), Some(Reservation::Refused(refusal))) => {
            refuse(
                &pools,
                &planned.speaker,
                Place::Issue(issue),
                Some(planned.actor_id),
                &refusal,
            )
            .await;
            AssignmentOutcome::Refused(refusal)
        }
        (AssignmentPlan::Start(planned), Some(Reservation::Run { run_id, attempt_id })) => {
            enqueue(
                &pools,
                launcher,
                &planned,
                Place::Issue(issue),
                run_id,
                attempt_id,
            )
            .await
        }
        (AssignmentPlan::Start(_), None) => {
            tracing::error!(
                issue_id = issue.id,
                "an agent run passed its checks but its assignment wrote no run; nothing started"
            );
            AssignmentOutcome::NotAnAgent
        }
    }
}

pub(super) fn repo_path(launcher: &AgentRunLauncher<'_>, speaker: &Speaker) -> std::path::PathBuf {
    launcher
        .repo_root
        .join(format!("{}/{}.git", speaker.owner, speaker.name))
}

/// Queue the pipeline of `attempt_id`, and say how that went: the bot
/// answers where it was asked ([`Place`]) that it is on it, with a link to
/// the run's live log, or why it could not start.
pub(super) async fn enqueue(
    pools: &crate::db::Db,
    launcher: &AgentRunLauncher<'_>,
    planned: &PlannedRun,
    place: Place<'_>,
    run_id: i64,
    attempt_id: i64,
) -> AssignmentOutcome {
    let write = pools.write();
    let ci = &launcher.ci;
    let enqueued = ci
        .trigger
        .enqueue_agent_run(crate::ci::AgentRunPipelineParams {
            db: write,
            repo_root: launcher.repo_root,
            repo_id: planned.repository_id,
            commit_sha: &planned.commit_sha,
            ref_name: &planned.ref_name,
            image: &planned.job.image,
            command: &planned.job.command,
            runner_tags: &planned.job.runner_tags,
            timeout_secs: planned.job.timeout_secs,
            triggered_by: Some(planned.actor_id),
            attempt_id,
            docker_enabled: ci.docker_enabled,
            external_runners: ci.external_runners,
            allow_host_runner: ci.allow_host_runner,
            jwt_secret: ci.jwt_secret,
            encryption_key: ci.encryption_key,
            external_url: ci.external_url,
        })
        .await;
    let bot = &planned.speaker.bot;
    match enqueued {
        Ok(pipeline_id) => {
            record(
                write,
                Some(planned.actor_id),
                "agent.run_started",
                planned.repository_id,
                serde_json::json!({
                    "run_id": run_id,
                    "bot": bot.username,
                    place.audit_key(): place.number(),
                    "pipeline_id": pipeline_id,
                    "commit_sha": planned.commit_sha,
                }),
            )
            .await;
            let log = pipeline_link(
                launcher.ci.external_url,
                &planned.speaker.owner,
                &planned.speaker.name,
                pipeline_id,
            );
            say(
                pools,
                &planned.speaker,
                place,
                format!("I'm on it. You can follow my log as I work: {log}"),
            )
            .await;
            AssignmentOutcome::Started {
                run_id,
                pipeline_id,
            }
        }
        Err(error)
            if error
                .downcast_ref::<crate::ci::AttemptNotWaiting>()
                .is_some() =>
        {
            tracing::info!(run_id, attempt_id, "{error:#}; nothing was queued");
            AssignmentOutcome::NoLongerWaiting { run_id }
        }
        Err(error) => {
            let reason = crate::error::client_facing_message(&error)
                .unwrap_or_else(|| "the run's pipeline could not be created".to_string());
            tracing::error!(
                run_id,
                number = place.number(),
                error = %format!("{error:#}"),
                "an agent run passed its checks, but its pipeline could not be created"
            );
            match end_run(pools, run_id, "failed", &reason).await {
                Ok(Some(ended)) => {
                    after_end(
                        pools,
                        ended,
                        format!("I could not start working on this: {reason}."),
                    )
                    .await
                }
                Ok(None) => {}
                Err(error) => tracing::error!(
                    run_id,
                    error = %format!("{error:#}"),
                    "an agent run whose pipeline could not be created is still recorded as active"
                ),
            }
            AssignmentOutcome::Failed { run_id, reason }
        }
    }
}

/// The page of a run's pipeline, where its job's log streams while it runs:
/// the same `…/pipelines?pipeline=<id>` the API's `html_url` names.
pub fn pipeline_link(
    external_url: Option<&str>,
    owner: &str,
    name: &str,
    pipeline_id: i64,
) -> String {
    format!(
        "{}/{owner}/{name}/pipelines?pipeline={pipeline_id}",
        external_url.unwrap_or("").trim_end_matches('/')
    )
}

/// What the run's single job executes, once every check has passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RunJob {
    image: String,
    command: String,
    runner_tags: Vec<String>,
    timeout_secs: i64,
}

pub(super) fn already_running() -> Refusal {
    Refusal::new(
        "run_in_progress",
        "I am already working on something in this repository; assign me again when that run has finished.",
    )
}

pub(super) fn day_spent(runs_per_day: i64) -> Refusal {
    Refusal::new(
        "daily_limit",
        format!(
            "I have started all {runs_per_day} of my runs for today (UTC); assign me again tomorrow, or ask my owner to raise the limit."
        ),
    )
}

/// The job a saved profile runs, under the instance's ceilings, or why it
/// cannot run here.
pub(super) fn runnable_job(
    launcher: &AgentRunLauncher<'_>,
    saved: &SavedProfile,
) -> Result<std::result::Result<RunJob, Refusal>> {
    let ci = &launcher.ci;
    if !ci.docker_enabled && !ci.external_runners {
        return Ok(Err(Refusal::new(
            "no_docker",
            "I run only in a Docker container, and this instance has neither Docker for CI nor external runners.",
        )));
    }
    if ci.external_url.is_none() {
        return Ok(Err(Refusal::new(
            "no_server_url",
            "I cannot reach this instance from my container: it has no public address. An admin can set `[server] external_url`.",
        )));
    }
    let preset = Preset::parse(&saved.profile.preset)?;
    let image = saved
        .profile
        .image
        .clone()
        .or_else(|| preset.default_image().map(str::to_string));
    let command = saved
        .profile
        .command
        .clone()
        .or_else(|| preset.command().map(str::to_string));
    let (Some(image), Some(command)) = (image, command) else {
        return Ok(Err(Refusal::new(
            "preset_not_runnable",
            format!(
                "The {} preset cannot run on this instance yet; my owner can use the custom preset with an image and a command.",
                preset.as_str()
            ),
        )));
    };
    Ok(Ok(RunJob {
        image,
        command: super::job::job_script(&command),
        runner_tags: saved.runner_tags(),
        timeout_secs: launcher.limits.timeout_secs(saved),
    }))
}

/// The bot has nothing to run.
pub(super) fn no_profile() -> Refusal {
    Refusal::new(
        "no_profile",
        "I have no agent profile, so there is nothing for me to run. My owner can set one up \
         under Settings → Agents.",
    )
}

/// Recheck after the repository is held, without reading Git under the lock.
/// Both the quota debit and the job sent to CI must use this profile.
pub(crate) async fn refresh_plan(
    txn: &sea_orm::DatabaseTransaction,
    launcher: &AgentRunLauncher<'_>,
    planned: &mut PlannedRun,
) -> Result<std::result::Result<i64, Refusal>> {
    let Some(repository) = rg_db::ops::repo_ops::find_by_id(txn, planned.repository_id).await?
    else {
        return Ok(Err(Refusal::new(
            "repository_not_allowed",
            "The repository is gone.",
        )));
    };
    let Some(bot) = rg_db::ops::user_ops::find_by_id(txn, planned.speaker.bot.id)
        .await?
        .filter(|bot| bot.is_bot() && bot.username == planned.speaker.bot.username)
    else {
        return Ok(Err(Refusal::new(
            "bot_disabled",
            "The bot has changed or is gone.",
        )));
    };
    let saved = profile::get(txn, &bot).await?;
    match check_launch(
        txn,
        launcher,
        &repository,
        &bot,
        saved.as_ref(),
        Some(planned.actor_id),
    )
    .await?
    {
        Err(refusal) => Ok(Err(refusal)),
        Ok((job, limit)) => {
            planned.job = job;
            planned.runs_per_day = limit;
            Ok(Ok(saved
                .context("a checked agent has a profile")?
                .profile
                .max_iterations))
        }
    }
}

/// Every check of D6, in the order a person would want to hear about them.
///
/// `Ok(Err(..))` is a refusal; `Err(..)` is a check that could not run, which
/// starts nothing and is logged by the caller.
pub(super) async fn check_launch(
    db: &impl ConnectionTrait,
    launcher: &AgentRunLauncher<'_>,
    repository: &rg_db::entities::repository::Model,
    bot: &user::Model,
    saved: Option<&SavedProfile>,
    actor_id: Option<i64>,
) -> Result<std::result::Result<(RunJob, i64), Refusal>> {
    if !launcher.enabled {
        return Ok(Err(Refusal::new(
            "agents_disabled",
            "I cannot start: agent runs are turned off on this instance.",
        )));
    }

    // 2. A person, not a bot and not a token issued for a run.
    let from_run_token = crate::auth::credential_context::current()
        .is_some_and(|credential| credential.agent_run_attempt_id.is_some());
    let actor = match actor_id {
        Some(id) => rg_db::ops::user_ops::find_by_id(db, id).await?,
        None => None,
    };
    let Some(actor) = actor.filter(|actor| actor.is_usable() && !actor.is_bot() && !from_run_token)
    else {
        return Ok(Err(Refusal::new(
            "not_a_person",
            "I start only when a person assigns me; bots and agent runs cannot.",
        )));
    };
    // 3. With write access.
    if !crate::repo::service::can_write_repo_uncached(db, repository, Some(actor.id)).await? {
        return Ok(Err(Refusal::new(
            "assigner_cannot_write",
            format!(
                "I start only for someone with write access to this repository, and @{} has none.",
                actor.username
            ),
        )));
    }

    // A bot works for its owner, on the owner's key, whoever asks it to.
    match bot_standing(db, bot).await? {
        BotStanding::Stands => {}
        BotStanding::Disabled => {
            return Ok(Err(Refusal::new(
                "bot_disabled",
                "I cannot start: my account is disabled.",
            )))
        }
        BotStanding::OwnerDisabled => return Ok(Err(Refusal::new(
            "owner_disabled",
            "I cannot start: my owner's account is disabled, and I work only while it is active.",
        ))),
    }

    // 4. A profile, switched on.
    let Some(saved) = saved else {
        return Ok(Err(no_profile()));
    };
    if !saved.profile.enabled {
        return Ok(Err(Refusal::new(
            "profile_disabled",
            "My agent profile is switched off; my owner can turn it on under Settings → Agents.",
        )));
    }
    // 5. In a repository the owner listed.
    if !saved.repository_ids.contains(&repository.id) {
        return Ok(Err(Refusal::new(
            "repository_not_allowed",
            "My owner has not allowed me to work in this repository.",
        )));
    }
    // 6. The bot may write here itself.
    if !crate::repo::service::can_write_repo_uncached(db, repository, Some(bot.id)).await? {
        return Ok(Err(Refusal::new(
            "bot_cannot_write",
            "I need write access to this repository to push a branch; add me as a collaborator with write access.",
        )));
    }

    // 7. Something to run it on.
    let job = match runnable_job(launcher, saved)? {
        Ok(job) => job,
        Err(refusal) => return Ok(Err(refusal)),
    };
    // 8. One active run per bot in a repository (D9). The unique index decides
    // it for good when the run is written; asking first lets the common case
    // say so before anything is written. The day's allowance is only ever
    // decided by the write (see `reserve`).
    let active = agent_run::Entity::find()
        .filter(agent_run::Column::RepositoryId.eq(repository.id))
        .filter(agent_run::Column::BotId.eq(bot.id))
        .filter(agent_run::Column::Active.eq(true))
        .one(db)
        .await
        .context("db: look for an active agent run")?;
    if active.is_some() {
        return Ok(Err(already_running()));
    }

    Ok(Ok((job, launcher.limits.runs_per_day(saved))))
}

// ── Ending a run ───────────────────────────────────────────────────────────

/// End run `run_id` as `status` in `db` (a transaction, or a connection), if
/// it is still active; `None` when something else ended it first.
///
/// One conditional write decides who ends a run; the winner finishes the
/// run's open attempts, deletes their tokens and cancels their pipelines in
/// the same `db`, so a run that is no longer active holds no token that works
/// and no job a runner will start. What needs the commit first — the bot's
/// comment, the audit row — is the returned [`EndedRun`]'s, for
/// [`after_end`].
///
/// The attempts are finished before their pipelines are read: a pipeline is
/// queued only for an attempt that has not finished
/// ([`rg_db::ops::agent_run_ops::link_attempt_pipeline`]), so one that is not
/// seen here will not come after.
///
/// The run is locked first and its pipelines' jobs last, which is the order a
/// hand-out of the job takes them in too
/// ([`rg_db::ops::pipeline_ops::assign_job_with_mask_snapshot`]).
pub async fn end_run_in(
    db: &impl ConnectionTrait,
    run_id: i64,
    status: &'static str,
    reason: &str,
) -> Result<Option<EndedRun>> {
    let Some(run) = agent_run::Entity::find_by_id(run_id)
        .one(db)
        .await
        .context("db: find the agent run to end")?
    else {
        return Ok(None);
    };
    let now = Utc::now();
    // One that asked did not fail, and has the question to show.
    let shown = (status != super::question::ASKED).then_some(reason);
    if !rg_db::ops::agent_run_ops::finish_run(db, run_id, status, shown, now).await? {
        return Ok(None);
    }
    agent_run_attempt::Entity::update_many()
        .col_expr(
            agent_run_attempt::Column::FinishedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(agent_run_attempt::Column::RunId.eq(run_id))
        .filter(agent_run_attempt::Column::FinishedAt.is_null())
        .exec(db)
        .await
        .context("db: finish an agent run's attempts")?;
    let attempts = rg_db::ops::agent_run_ops::attempts_of_run(db, run_id).await?;
    for attempt in &attempts {
        crate::auth::access_token::revoke_for_agent_run_attempt(db, attempt.id).await?;
        // A pipeline that already finished stays as it finished.
        if let Some(pipeline_id) = attempt.pipeline_id {
            rg_db::ops::pipeline_ops::cancel_pipeline_chain_in_transaction(db, pipeline_id).await?;
        }
    }
    Ok(Some(EndedRun {
        run,
        status,
        reason: reason.to_string(),
        by: None,
        pipelines: attempts
            .iter()
            .filter_map(|attempt| attempt.pipeline_id)
            .collect(),
    }))
}

/// [`end_run_in`] in a transaction of its own, retried on the contention a
/// concurrent writer causes (an SQLite read upgraded to a write, a deadlock
/// victim) — the same budget every request write has.
async fn end_run(
    pools: &crate::db::Db,
    run_id: i64,
    status: &'static str,
    reason: &str,
) -> Result<Option<EndedRun>> {
    let write = pools.write();
    rg_db::contention::retry_transaction("end an agent run", || async move {
        let txn = write
            .begin()
            .await
            .context("db: begin ending an agent run")?;
        match end_run_in(&txn, run_id, status, reason).await {
            Ok(ended) => {
                txn.commit()
                    .await
                    .context("db: commit the end of an agent run")?;
                Ok(ended)
            }
            Err(error) => {
                if let Err(rollback_error) = txn.rollback().await {
                    tracing::warn!(
                        run_id,
                        error = %format!("{rollback_error:#}"),
                        "ending an agent run failed and could not be rolled back"
                    );
                }
                Err(error)
            }
        }
    })
    .await
}

/// What came of ending a run by what it was read to have left.
enum Ending {
    Ended(Box<EndedRun>),
    /// Another ender was first.
    AlreadyEnded,
    /// It has left something else since that was read, and goes on until its outcome
    /// is read again.
    Overtaken,
}

/// [`end_run`], if `run` has still left just what its outcome was read from. A request
/// the agent made before its job ended may be recording a pull request, a question or
/// an issue all this time: it holds the run while it does, and so does this.
async fn end_run_that_left(
    pools: &crate::db::Db,
    run: &agent_run::Model,
    attempt_id: i64,
    left: &Left,
    status: &'static str,
    reason: &str,
) -> Result<Ending> {
    let write = pools.write();
    rg_db::contention::retry_transaction("end an agent run", || async move {
        // Dropped without a commit, it leaves everything as it was.
        let txn = write
            .begin()
            .await
            .context("db: begin ending an agent run")?;
        match left_by(&txn, run, attempt_id).await? {
            None => return Ok(Ending::AlreadyEnded),
            Some(now) if now != *left => return Ok(Ending::Overtaken),
            Some(_) => {}
        }
        let Some(ended) = end_run_in(&txn, run.id, status, reason).await? else {
            return Ok(Ending::AlreadyEnded);
        };
        txn.commit()
            .await
            .context("db: commit the end of an agent run")?;
        Ok(Ending::Ended(Box::new(ended)))
    })
    .await
}

/// What a run [`end_run_in`] ended does once that has committed: record
/// `agent.run_finished`, and have the bot say `message` on the issue.
pub async fn after_end(db: &impl crate::db::DbPools, ended: EndedRun, message: String) {
    tell_of_end(&db.owned(), ended, Some(message)).await;
}

/// [`after_end`], without a word of the bot when there is no `message`.
async fn tell_of_end(pools: &crate::db::Db, ended: EndedRun, message: Option<String>) {
    let write = pools.write();
    // `end_run_in` has cancelled them already. This is a second look in case it
    // could not see one, and finds nothing left to do.
    for &pipeline_id in &ended.pipelines {
        if let Err(error) =
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(write, pipeline_id).await
        {
            tracing::error!(
                run_id = ended.run.id,
                pipeline_id,
                error = %format!("{error:#}"),
                "the pipeline of an ended agent run could not be checked for being cancelled"
            );
        }
    }
    let bot = rg_db::ops::user_ops::find_by_id(pools.read(), ended.run.bot_id)
        .await
        .ok()
        .flatten();
    let issue = match ended.run.issue_id {
        Some(issue_id) => rg_db::ops::issue_ops::find_by_id(pools.read(), issue_id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let pull_request = match ended.run.pull_request_id {
        Some(pr_id) => rg_db::ops::pull_request_ops::find_by_id(pools.read(), pr_id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    record(
        write,
        ended.by,
        "agent.run_finished",
        ended.run.repository_id,
        serde_json::json!({
            "run_id": ended.run.id,
            "bot": bot.as_ref().map(|bot| bot.username.clone()),
            "issue": issue.as_ref().map(|issue| issue.number),
            "pull_request": pull_request.as_ref().map(|pr| pr.number),
            "outcome": ended.status,
            "reason": ended.reason,
        }),
    )
    .await;
    let (Some(bot), Some(message)) = (bot, message) else {
        return;
    };
    // An iteration answers on its pull request, where it was asked for —
    // unless the pull request was closed meanwhile, which takes no review: the
    // issue hears it then.
    let place = match (&pull_request, &issue) {
        (Some(pr), _) if pr.state == "open" => Place::PullRequest(pr),
        (_, Some(issue)) => Place::Issue(issue),
        _ => return,
    };
    match crate::repo::service::repository_identity(pools.read(), ended.run.repository_id).await {
        Ok((owner, name)) => {
            say(pools, &Speaker { bot, owner, name }, place, message).await;
        }
        Err(error) => tracing::warn!(
            run_id = ended.run.id,
            error = %format!("{error:#}"),
            "an ended agent run's repository could not be named for the bot's comment"
        ),
    }
}

/// The active runs of `previous_assignee` on `issue_id`, which taking the issue
/// from it stops. Refused unless `actor_id` may cancel each of them
/// ([`may_cancel`]); the server itself, which names nobody, may.
pub async fn runs_to_unassign(
    db: &DatabaseConnection,
    issue_id: i64,
    previous_assignee: i64,
    actor_id: Option<i64>,
) -> Result<Vec<i64>> {
    let mut runs = Vec::new();
    for run in rg_db::ops::agent_run_ops::active_runs_of_issue(db, issue_id).await? {
        if run.bot_id != previous_assignee {
            continue;
        }
        if let Some(actor_id) = actor_id {
            let repository = rg_db::ops::repo_ops::find_by_id(db, run.repository_id)
                .await?
                .ok_or_else(|| crate::error::not_found("repository"))?;
            let repo_admin =
                crate::repo::service::can_admin_repo(db, &repository, Some(actor_id)).await?;
            if !may_cancel(db, &run, actor_id, repo_admin).await? {
                let bot = rg_db::ops::user_ops::find_by_id(db, run.bot_id)
                    .await?
                    .map_or_else(|| "The bot".to_string(), |bot| format!("@{}", bot.username));
                return Err(crate::error::forbidden(format!(
                    "{bot} is working on this issue, and taking the issue from it stops its run: \
                     that is up to whoever started the run, the bot's owner or an admin of this \
                     repository"
                )));
            }
        }
        runs.push(run.id);
    }
    Ok(runs)
}

/// End, in `txn`, the active runs of `previous_assignee` on `issue_id`: the
/// issue was unassigned from it, or assigned to someone else, by `actor_id`.
///
/// `allowed` is what [`runs_to_unassign`] let them stop. A run that began since
/// was not asked about, and the edit is refused.
pub async fn end_for_unassignment(
    txn: &impl ConnectionTrait,
    issue_id: i64,
    previous_assignee: i64,
    allowed: &[i64],
    actor_id: Option<i64>,
) -> Result<Vec<EndedRun>> {
    let mut ended = Vec::new();
    for run in rg_db::ops::agent_run_ops::active_runs_of_issue(txn, issue_id).await? {
        if run.bot_id != previous_assignee {
            continue;
        }
        if !allowed.contains(&run.id) {
            return Err(crate::error::conflict(
                "the bot began to work on this issue meanwhile; reload the issue and try again",
            ));
        }
        if let Some(mut run) = end_run_in(
            txn,
            run.id,
            "cancelled",
            "the issue was unassigned from the bot",
        )
        .await?
        {
            run.by = actor_id;
            ended.push(run);
        }
    }
    Ok(ended)
}

/// The bot's comment on an issue a run of it was stopped on by unassigning.
pub const UNASSIGNED_MESSAGE: &str =
    "I stopped working on this: the issue is no longer assigned to me.";

/// Why the profile of `bot` no longer allows a run in `repository_id`, if it
/// does not.
pub(super) fn withdrawn_by_profile(
    saved: Option<&SavedProfile>,
    repository_id: i64,
) -> Option<&'static str> {
    match saved {
        None => Some("the bot's agent profile was deleted"),
        Some(saved) if !saved.profile.enabled => Some("the bot's agent profile was switched off"),
        Some(saved) if !saved.repository_ids.contains(&repository_id) => {
            Some("the bot's agent profile no longer lists this repository")
        }
        Some(_) => None,
    }
}

/// Whether a bot may work at all, whatever it may write to: neither access nor
/// a profile says so of an account that was disabled.
pub(super) enum BotStanding {
    Stands,
    Disabled,
    /// A bot stops with the person it answers to.
    OwnerDisabled,
}

impl BotStanding {
    /// Why a run of the bot ends, and its job is handed nothing.
    pub(super) fn refusal(&self) -> Option<&'static str> {
        match self {
            Self::Stands => None,
            Self::Disabled => Some("the bot's account is disabled"),
            Self::OwnerDisabled => Some("the account of the bot's owner is disabled"),
        }
    }
}

pub(super) async fn bot_standing(
    db: &impl ConnectionTrait,
    bot: &user::Model,
) -> Result<BotStanding> {
    if !bot.is_usable() {
        return Ok(BotStanding::Disabled);
    }
    Ok(
        if rg_db::ops::user_ops::bot_owner_is_usable(db, bot).await? {
            BotStanding::Stands
        } else {
            BotStanding::OwnerDisabled
        },
    )
}

/// Why `run` may not go on, if it may not: what let it start is gone. The one
/// place that says so, for [`recover`] and for whoever takes the profile or the
/// access away.
///
/// Besides its bot's profile, a run rests on two people's word (the checks of
/// [`check_launch`]): it works because the person who started it may write to
/// the repository, and pushes with the bot's own access. Neither outlives the
/// access. And the bot itself stops with its owner, whose key it spends.
async fn withdrawn(
    db: &DatabaseConnection,
    run: &agent_run::Model,
    bot: Option<&user::Model>,
    saved: Option<&SavedProfile>,
) -> Result<Option<String>> {
    if let Some(reason) = withdrawn_by_profile(saved, run.repository_id) {
        return Ok(Some(reason.to_string()));
    }
    lost_access(db, run, bot).await
}

/// Check both writers at hand-out as well as in recovery. A claim holds
/// the run already, so read grants in its transaction without taking the
/// profile or repository locks in reverse order.
pub(super) async fn lost_access(
    db: &impl ConnectionTrait,
    run: &agent_run::Model,
    bot: Option<&user::Model>,
) -> Result<Option<String>> {
    if let Some(bot) = bot {
        if let Some(reason) = bot_standing(db, bot).await?.refusal() {
            return Ok(Some(reason.to_string()));
        }
    }
    let Some(repository) = rg_db::ops::repo_ops::find_by_id(db, run.repository_id).await? else {
        return Ok(Some("the repository is gone".to_string()));
    };
    let may_write = |user: Option<user::Model>| {
        let repository = &repository;
        async move {
            match user.filter(user::Model::is_usable) {
                Some(user) => {
                    crate::repo::service::can_write_repo_uncached(db, repository, Some(user.id))
                        .await
                }
                None => Ok(false),
            }
        }
    };
    if !may_write(bot.cloned()).await? {
        return Ok(Some(
            "the bot no longer has write access to this repository".to_string(),
        ));
    }
    let starter = rg_db::ops::user_ops::find_by_id(db, run.triggered_by).await?;
    let who = starter.as_ref().map_or_else(
        || "the person who asked me".to_string(),
        |starter| format!("@{}, who asked me,", starter.username),
    );
    if !may_write(starter).await? {
        return Ok(Some(format!(
            "{who} no longer has write access to this repository"
        )));
    }
    Ok(None)
}

/// End `run_id` for `reason`, which [`withdrawn`] gave, and have the bot say
/// so; `false` when something else ended it first. `by` took it away.
async fn stop_withdrawn(
    pools: &crate::db::Db,
    run_id: i64,
    reason: &str,
    by: Option<i64>,
) -> Result<bool> {
    let Some(mut ended) = end_run(pools, run_id, "cancelled", reason).await? else {
        return Ok(false);
    };
    ended.by = by;
    after_end(
        pools,
        ended,
        format!("I stopped working on this: {reason}."),
    )
    .await;
    Ok(true)
}

/// End every active run that `user_id` started, or whose bot they are or own,
/// and that may not go on without the access they had. For whoever takes access
/// away, `by`, once that has committed; [`recover`] asks the same question, so
/// a run is stopped even if this call never ran.
///
/// A run that could not be stopped does not keep the others going, and is an
/// error once all have been tried: whoever asks must not say that they ended.
pub async fn end_runs_without_access(
    db: &impl crate::db::DbPools,
    user_id: i64,
    by: Option<i64>,
) -> Result<()> {
    let pools = db.owned();
    let their_bots: Vec<i64> = rg_db::ops::user_ops::list_bots_by_owner(pools.read(), user_id)
        .await?
        .into_iter()
        .map(|bot| bot.id)
        .collect();
    let mut runs = rg_db::ops::agent_run_ops::active_runs(pools.read()).await?;
    runs.retain(|run| {
        run.triggered_by == user_id || run.bot_id == user_id || their_bots.contains(&run.bot_id)
    });
    end_those_without_access(&pools, runs, by).await
}

/// [`end_runs_without_access`] for everybody who worked in `repository_id`, once it has
/// gone to another namespace. Its former members have no access there, and nobody lists
/// them.
pub async fn end_runs_left_behind(
    db: &impl crate::db::DbPools,
    repository_id: i64,
    by: Option<i64>,
) -> Result<()> {
    let pools = db.owned();
    let mut runs = rg_db::ops::agent_run_ops::active_runs(pools.read()).await?;
    runs.retain(|run| run.repository_id == repository_id);
    end_those_without_access(&pools, runs, by).await
}

async fn end_those_without_access(
    pools: &crate::db::Db,
    runs: Vec<agent_run::Model>,
    by: Option<i64>,
) -> Result<()> {
    let mut failed = None;
    for run in runs {
        if let Err(error) = end_without_access(pools, &run, by).await {
            failed = Some(error.context(format!("agent run {} goes on", run.id)));
        }
    }
    failed.map_or(Ok(()), Err)
}

async fn end_without_access(
    pools: &crate::db::Db,
    run: &agent_run::Model,
    by: Option<i64>,
) -> Result<()> {
    let read = pools.read();
    let bot = rg_db::ops::user_ops::find_by_id(read, run.bot_id).await?;
    let saved = match &bot {
        Some(bot) => profile::get(read, bot).await?,
        None => None,
    };
    if let Some(reason) = withdrawn(read, run, bot.as_ref(), saved.as_ref()).await? {
        stop_withdrawn(pools, run.id, &reason, by).await?;
    }
    Ok(())
}

/// End every active run of `bot` that its profile, as saved now, no longer
/// allows: the profile was deleted or switched off, or its repository was
/// taken off the list. Called after the profile is written; [`recover`] asks
/// the same question, so a run is stopped even if this call never ran. An error
/// says that one goes on, as in [`end_runs_without_access`].
pub async fn end_runs_withdrawn_by_profile(
    db: &impl crate::db::DbPools,
    bot: &user::Model,
) -> Result<()> {
    let pools = db.owned();
    let saved = profile::get(pools.read(), bot).await?;
    let mut failed = None;
    for run in rg_db::ops::agent_run_ops::active_runs_of_bot(pools.read(), bot.id).await? {
        let ended = async {
            if let Some(reason) = withdrawn(pools.read(), &run, Some(bot), saved.as_ref()).await? {
                stop_withdrawn(&pools, run.id, &reason, None).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        if let Err(error) = ended.await {
            failed = Some(error.context(format!("agent run {} goes on", run.id)));
        }
    }
    failed.map_or(Ok(()), Err)
}

// ── Cancelling a run ───────────────────────────────────────────────────────

/// What a person's request to cancel a run came to (card_231f9eb28ee3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// This request ended the run.
    Cancelled,
    /// The run had already ended — by itself, or by another ender first.
    AlreadyEnded,
    /// The person may not cancel this run.
    NotAllowed,
}

/// Whether `actor_id` may cancel `run`: the person who asked for it, the
/// bot's owner, or an admin of its repository (`repo_admin`, decided by the
/// HTTP gate that admitted the request). Never a bot, and never a request
/// made with an agent run's token — an agent does not cancel runs, its own
/// or another's.
///
/// Write access alone is not enough: anyone who may write could otherwise
/// stop every run in the repository, and the run spends its bot owner's key
/// on the assigner's request — those two, and whoever administers the
/// repository, are the ones it answers to.
pub async fn may_cancel(
    db: &DatabaseConnection,
    run: &agent_run::Model,
    actor_id: i64,
    repo_admin: bool,
) -> Result<bool> {
    if !cancels_runs(db, actor_id).await? {
        return Ok(false);
    }
    let bot = rg_db::ops::user_ops::find_by_id(db, run.bot_id).await?;
    Ok(is_theirs_to_cancel(run, bot.as_ref(), actor_id, repo_admin))
}

/// Whether `actor_id` cancels any run at all: a person, and not with the token of a run.
pub async fn cancels_runs(db: &DatabaseConnection, actor_id: i64) -> Result<bool> {
    let from_run_token = crate::auth::credential_context::current()
        .is_some_and(|credential| credential.agent_run_attempt_id.is_some());
    if from_run_token {
        return Ok(false);
    }
    let actor = rg_db::ops::user_ops::find_by_id(db, actor_id).await?;
    Ok(actor.is_some_and(|actor| actor.is_usable() && !actor.is_bot()))
}

/// Whether `run` of `bot` is one that `actor_id`, who [`cancels_runs`], may cancel.
pub fn is_theirs_to_cancel(
    run: &agent_run::Model,
    bot: Option<&user::Model>,
    actor_id: i64,
    repo_admin: bool,
) -> bool {
    run.triggered_by == actor_id
        || bot.and_then(|bot| bot.bot_owner_id) == Some(actor_id)
        || repo_admin
}

/// The run whose attempt pipeline `pipeline_id` carries, if any.
pub async fn run_of_pipeline(
    db: &DatabaseConnection,
    pipeline_id: i64,
) -> Result<Option<agent_run::Model>> {
    Ok(
        rg_db::ops::agent_run_ops::attempt_of_pipeline(db, pipeline_id)
            .await?
            .map(|(run, _)| run),
    )
}

/// Cancel run `run_id` for `actor_id`, queued or running: the one transition
/// out of active ([`end_run_in`]) cancels its pipeline — which stops its job's
/// container on either runner — and deletes its attempts' tokens; then the
/// bot says so on the issue and `agent.run_finished` names who cancelled it.
pub async fn cancel(
    db: &impl crate::db::DbPools,
    run_id: i64,
    actor_id: i64,
    repo_admin: bool,
) -> Result<CancelOutcome> {
    let pools = db.owned();
    let Some(run) = agent_run::Entity::find_by_id(run_id)
        .one(pools.read())
        .await
        .context("db: find the agent run to cancel")?
    else {
        return Ok(CancelOutcome::AlreadyEnded);
    };
    if !may_cancel(pools.read(), &run, actor_id, repo_admin).await? {
        return Ok(CancelOutcome::NotAllowed);
    }
    if run.active != Some(true) {
        return Ok(CancelOutcome::AlreadyEnded);
    }
    let who = rg_db::ops::user_ops::find_by_id(pools.read(), actor_id)
        .await?
        .map(|user| user.username)
        .unwrap_or_else(|| "someone".to_string());
    let reason = format!("cancelled by @{who}");
    match end_run(&pools, run_id, "cancelled", &reason).await? {
        Some(mut ended) => {
            ended.by = Some(actor_id);
            after_end(
                &pools,
                ended,
                format!("I stopped working on this: @{who} cancelled my run."),
            )
            .await;
            Ok(CancelOutcome::Cancelled)
        }
        None => Ok(CancelOutcome::AlreadyEnded),
    }
}

// ── The outcome of a run ───────────────────────────────────────────────────

/// How many lines of the job's log a failure comment quotes.
pub const FAILURE_LOG_LINES: usize = 30;

/// What a settled pipeline makes of the run whose attempt it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The first run opened its pull request; an iteration moved its branch.
    Succeeded {
        message: String,
    },
    Failed {
        reason: String,
        message: String,
    },
    /// The run opened no pull request and left a question.
    Asked,
    /// The job ran past the run's time limit.
    TimedOut {
        message: String,
    },
    Cancelled,
}

/// End the run of the attempt pipeline `pipeline_id` carries, now that the
/// pipeline settled — the one place both runners hand a run's result to
/// (card_f42b96e48e66). Nothing for a pipeline of no run, a pipeline still
/// active, a run another ender already ended, or an attempt the run has moved
/// past.
///
/// - First run: the job succeeded **and** the run opened a pull request →
///   `succeeded`. A job that exited 0 without one is `failed`, with the tail
///   of its log, never a quiet success. One that left a question instead is
///   `asked`, and the question is posted (`super::question`).
/// - Iteration (the run works on a pull request): the job succeeded and the
///   branch's head moved since the run started → `succeeded`, no new pull
///   request asked for.
/// - The job failed → `failed` with the tail of its log; the pipeline was
///   cancelled → `cancelled`.
///
/// The token goes first: nothing works for the run any more, whatever it did. An
/// error is for the caller's log. The run stays active, and [`recover`] asks
/// again every minute. Only an outcome that stays unreadable for
/// [`OUTCOME_WAIT_LIMIT`] ends the run without one, and only there.
///
/// `repo_root` is where the instance keeps its repositories.
pub async fn pipeline_settled(
    db: &impl crate::db::DbPools,
    repo_root: &Path,
    pipeline_id: i64,
) -> Result<bool> {
    settle(&db.owned(), repo_root, pipeline_id, false).await
}

/// [`pipeline_settled`], which with `may_give_up` ends a run whose outcome could
/// not be read for [`OUTCOME_WAIT_LIMIT`].
async fn settle(
    pools: &crate::db::Db,
    repo_root: &Path,
    pipeline_id: i64,
    may_give_up: bool,
) -> Result<bool> {
    let read = pools.read();
    let Some((run, attempt)) =
        rg_db::ops::agent_run_ops::attempt_of_pipeline(read, pipeline_id).await?
    else {
        return Ok(false);
    };
    if run.active != Some(true) {
        return Ok(false);
    }
    let latest = rg_db::ops::agent_run_ops::attempts_of_run(read, run.id)
        .await?
        .into_iter()
        .map(|attempt| attempt.id)
        .max();
    if latest != Some(attempt.id) {
        return Ok(false);
    }
    let Some(pipeline) = rg_db::ops::pipeline_ops::get_pipeline(read, pipeline_id).await? else {
        return Ok(false);
    };
    if rg_db::ops::pipeline_ops::is_finished_pipeline_work(&pipeline.status) {
        rg_db::contention::retry_transaction("revoke the token of an agent run", || {
            crate::auth::access_token::revoke_for_agent_run_attempt(pools.write(), attempt.id)
        })
        .await?;
    }
    for _ in 0..OUTCOME_READS {
        let (outcome, left) = match outcome_of(pools, repo_root, &run, attempt.id, &pipeline).await
        {
            Ok(Some(read)) => read,
            Ok(None) => return Ok(false),
            Err(error) => {
                let since = unreadable_since(pools, &attempt)
                    .await
                    .with_context(|| format!("after failing to read what a run did: {error:#}"))?;
                let limit = chrono::Duration::from_std(OUTCOME_WAIT_LIMIT).unwrap_or_default();
                if !may_give_up || Utc::now() - since < limit {
                    return Err(error.context("read what an agent run did"));
                }
                tracing::error!(
                    run_id = run.id,
                    pipeline_id,
                    error = %format!("{error:#}"),
                    "what an agent run did could not be read for too long; the run ends as failed"
                );
                (never_read(), None)
            }
        };
        let (status, reason, message) = match outcome {
            Outcome::Asked => {
                match super::question::end_asking(pools, &run, attempt.id).await? {
                    super::question::Asking::Asked(asked) => {
                        let (ended, issue, comment) = *asked;
                        tell_of_end(pools, ended, None).await;
                        let asked = Some(run.triggered_by);
                        crate::issue::service::announce_comment(pools, &issue, &comment, asked)
                            .await;
                        return Ok(true);
                    }
                    // Most likely it has recorded a pull request meanwhile.
                    super::question::Asking::Overtaken => continue,
                    super::question::Asking::NowhereToAsk => {
                        let reason =
                            "the agent had a question, and its issue was closed before it could ask";
                        let message = format!("I could not finish this: {reason}.");
                        ("failed", reason.to_string(), message)
                    }
                }
            }
            Outcome::Succeeded { message } => ("succeeded", "finished".to_string(), message),
            Outcome::Failed { reason, message } => ("failed", reason, message),
            Outcome::TimedOut { message } => (
                "timed_out",
                "the run took longer than its time limit".to_string(),
                message,
            ),
            Outcome::Cancelled => (
                "cancelled",
                "the run's pipeline was cancelled".to_string(),
                "I stopped working on this: my run was cancelled.".to_string(),
            ),
        };
        let ending = match &left {
            Some(left) => end_run_that_left(pools, &run, attempt.id, left, status, &reason).await?,
            None => end_run(pools, run.id, status, &reason)
                .await?
                .map_or(Ending::AlreadyEnded, |ended| Ending::Ended(Box::new(ended))),
        };
        match ending {
            Ending::Ended(ended) => {
                after_end(pools, *ended, message).await;
                return Ok(true);
            }
            Ending::AlreadyEnded => return Ok(false),
            Ending::Overtaken => {}
        }
    }
    // Still active: `recover` comes back to it.
    Ok(false)
}

/// How many times in a row the outcome of a run is read when the run leaves something
/// else each time before it can be ended. Its token is gone by then, so only requests
/// already being answered can.
const OUTCOME_READS: usize = 5;

/// How long the server tries to find out what a run whose job is over did,
/// counted from its first failure to, before the run ends `failed`
/// (card_b81cd22a000b).
pub const OUTCOME_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// When the outcome of `attempt`, whose job is over, could not be read for the
/// first time: now, unless it is written down already. The attempt's own end is
/// where it is kept, which a restart does not move; the end of the job says
/// nothing, the server may have been down since.
async fn unreadable_since(
    pools: &crate::db::Db,
    attempt: &agent_run_attempt::Model,
) -> Result<chrono::DateTime<Utc>> {
    if let Some(since) = attempt.finished_at {
        return Ok(since);
    }
    let now = Utc::now();
    rg_db::contention::retry_transaction("end an agent run's attempt", || async move {
        agent_run_attempt::Entity::update_many()
            .col_expr(
                agent_run_attempt::Column::FinishedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(agent_run_attempt::Column::Id.eq(attempt.id))
            .filter(agent_run_attempt::Column::FinishedAt.is_null())
            .exec(pools.write())
            .await
            .context("db: end an agent run's attempt")
    })
    .await?;
    Ok(now)
}

/// The outcome of a run that could not be read for [`OUTCOME_WAIT_LIMIT`]. The
/// error stays in the server's log: everybody who may read the repository reads
/// the reason, and the error can name a path on the server.
fn never_read() -> Outcome {
    let reason = format!(
        "the job ended, and for {} minutes the server could not find out what it did; the \
         server's log says why",
        OUTCOME_WAIT_LIMIT.as_secs() / 60
    );
    let message = format!(
        "I cannot tell how my run went: {reason}. Look at my branch before you start me again."
    );
    Outcome::Failed { reason, message }
}

/// What a run whose job succeeded has left on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Left {
    /// The pull request it opened, by number.
    PullRequest(i64),
    /// A question. It comes before the issues the run created: whoever started the run
    /// is waited for, and the issues stay whatever the run ends as (ADR-0002).
    Question,
    /// The issues it created, by number. One deleted since has none.
    Issues(Vec<i64>),
    Nothing,
}

/// What `run` has left, read with the run locked until the end of `txn`; `None` once
/// the run has ended. Whatever records a result takes the same lock.
///
/// To be the transaction's first statement, like [`rg_db::ops::agent_run_ops::lock_run`].
async fn left_by(
    txn: &impl ConnectionTrait,
    run: &agent_run::Model,
    attempt_id: i64,
) -> Result<Option<Left>> {
    let Some(current) = rg_db::ops::agent_run_ops::lock_run(txn, run.id)
        .await?
        .filter(|current| current.active == Some(true))
    else {
        return Ok(None);
    };
    // A round of review opens no pull request and asks nothing.
    if run.pull_request_id.is_none() {
        if let Some(pr_id) = current.result_pull_request_id {
            if let Some(pr) = pull_request::Entity::find_by_id(pr_id)
                .one(txn)
                .await?
                .filter(|pr| is_the_runs_pull_request(&current, pr))
            {
                return Ok(Some(Left::PullRequest(pr.number)));
            }
        }
        if rg_db::ops::agent_run_question_ops::of_attempt(txn, attempt_id)
            .await?
            .is_some()
        {
            return Ok(Some(Left::Question));
        }
    }
    let created =
        rg_db::ops::agent_run_created_issue_ops::list_for_run_locked(txn, current.id).await?;
    if created.is_empty() {
        return Ok(Some(Left::Nothing));
    }
    let ids: Vec<i64> = created.iter().filter_map(|row| row.issue_id).collect();
    let numbers: std::collections::HashMap<i64, i64> =
        rg_db::ops::issue_ops::find_by_ids(txn, &ids)
            .await?
            .into_iter()
            .map(|issue| (issue.id, issue.number))
            .collect();
    Ok(Some(Left::Issues(
        ids.iter()
            .filter_map(|id| numbers.get(id).copied())
            .collect(),
    )))
}

/// [`pipeline_settled`]'s reading of `pipeline`; `None` while it is active. With the
/// outcome comes what it was read from, where that may still change before the run ends.
async fn outcome_of(
    pools: &crate::db::Db,
    repo_root: &Path,
    run: &agent_run::Model,
    attempt_id: i64,
    pipeline: &rg_db::entities::pipeline::Model,
) -> Result<Option<(Outcome, Option<Left>)>> {
    let db = pools.read();
    match pipeline.status.as_str() {
        "success" => {}
        "canceled" => return Ok(Some((Outcome::Cancelled, None))),
        "failed" | "error" | "skipped" => {
            let tail = log_tail(db, pipeline.id).await?;
            // Both runners end a job that outran its limit with this notice
            // in place of its log.
            if tail
                .lines()
                .any(|line| line.starts_with(crate::ci::JOB_TIMED_OUT_PREFIX))
            {
                let message =
                    "I could not finish this: my run took longer than its time limit.".to_string();
                return Ok(Some((Outcome::TimedOut { message }, None)));
            }
            return Ok(Some((failed("the agent's job failed", &tail), None)));
        }
        _ => return Ok(None),
    }
    if let Some(pr_id) = run.pull_request_id {
        // An iteration: the branch moved, or it created issues, or nothing was done.
        let pr = rg_db::ops::pull_request_ops::find_by_id(db, pr_id).await?;
        let moved = match &pr {
            Some(pr) if pr.head_sha.is_some() && pr.head_sha != run.commit_sha => true,
            Some(_) => branch_moved(db, repo_root, run).await?,
            None => false,
        };
        if let Some(pr) = pr.filter(|_| moved) {
            let message = format!("I pushed changes to #{}.", pr.number);
            return Ok(Some((Outcome::Succeeded { message }, None)));
        }
    }
    // Reading the pipeline and revoking the token may have taken long
    // enough for a result to land. Read under the same lock
    // its writer takes, before the first consistent read on MySQL.
    // Never hold the writer while reading a job log.
    let left = rg_db::contention::retry_transaction("read an agent result", || async {
        let txn = pools
            .write()
            .begin()
            .await
            .context("db: begin reading an agent result")?;
        let left = left_by(&txn, run, attempt_id).await;
        txn.rollback()
            .await
            .context("db: release the agent result")?;
        left
    })
    .await?;
    let Some(left) = left else {
        return Ok(None);
    };
    let outcome = match &left {
        Left::Question => Outcome::Asked,
        Left::PullRequest(number) => Outcome::Succeeded {
            message: format!("I opened #{number} for this."),
        },
        Left::Issues(numbers) => Outcome::Succeeded {
            message: format_created_issues_message(numbers),
        },
        Left::Nothing => failed(
            match run.pull_request_id {
                Some(_) => "the agent finished without pushing to the pull request's branch",
                None => "the agent finished without opening a pull request",
            },
            &log_tail(db, pipeline.id).await?,
        ),
    };
    Ok(Some((outcome, Some(left))))
}

fn format_created_issues_message(numbers: &[i64]) -> String {
    if numbers.is_empty() {
        return "I created issues for this.".to_string();
    }
    let list = numbers
        .iter()
        .map(|number| format!("#{number}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("I created {list} for this.")
}

/// Whether the branch an iteration may write is no longer at the commit the run
/// started from. Asked of the repository itself: a pull request learns of a push
/// from work done after the push was answered, and the job that pushed can end
/// before that.
async fn branch_moved(
    db: &DatabaseConnection,
    repo_root: &Path,
    run: &agent_run::Model,
) -> Result<bool> {
    let Some(branch) = run.write_ref_prefix.clone() else {
        return Ok(false);
    };
    let (owner, name) = crate::repo::service::repository_identity(db, run.repository_id).await?;
    let repo_path = repo_root.join(format!("{owner}/{name}.git"));
    let now = crate::blocking::run_blocking_git("read the branch an agent run wrote", move || {
        crate::repo::refs::ref_value(&repo_path, &branch)
    })
    .await?;
    Ok(now.is_some() && now != run.commit_sha)
}

/// Whether `pr` is one `run` can have opened: in the run's repository, by
/// its bot, from a branch of the repository itself under the refs the run
/// may write. Anything else recorded as its result is not counted as a
/// success (card_231f9eb28ee3).
fn is_the_runs_pull_request(
    run: &agent_run::Model,
    pr: &rg_db::entities::pull_request::Model,
) -> bool {
    opened_by_the_run(
        run,
        pr.repo_id,
        pr.author_id,
        &pr.head_branch,
        pr.head_repo_id,
    )
}

fn opened_by_the_run(
    run: &agent_run::Model,
    repo_id: i64,
    author_id: i64,
    head_branch: &str,
    head_repo_id: Option<i64>,
) -> bool {
    let Some(prefix) = run.write_ref_prefix.as_deref() else {
        return false;
    };
    let head = format!("refs/heads/{head_branch}");
    let under_prefix = if prefix.ends_with('/') {
        head.starts_with(prefix) && head.len() > prefix.len()
    } else {
        head == prefix
    };
    repo_id == run.repository_id
        && author_id == run.bot_id
        && head_repo_id.is_none()
        && under_prefix
}

fn failed(reason: &str, tail: &str) -> Outcome {
    let mut message = format!("I could not finish this: {reason}.");
    if !tail.trim().is_empty() {
        message.push_str(&format!(
            "\n\nThe end of my log:\n\n```\n{}\n```",
            tail.trim_end().replace("```", "'''")
        ));
    }
    Outcome::Failed {
        reason: reason.to_string(),
        message,
    }
}

/// How much of the end of a job's log is read for its tail, in characters.
const FAILURE_LOG_CHARS: i64 = 8 * 1024;

/// The last [`FAILURE_LOG_LINES`] lines of the pipeline's jobs' logs, as
/// stored — masked by the runner that wrote them. Read through the log's
/// chunks (`get_job_log_slice`), where the runners' appends land, and only
/// the end of each.
async fn log_tail(db: &DatabaseConnection, pipeline_id: i64) -> Result<String> {
    let mut log = String::new();
    for job in rg_db::ops::pipeline_ops::list_jobs_by_pipeline_without_logs(db, pipeline_id).await?
    {
        let total = rg_db::ops::pipeline_ops::get_job_log_slice(db, job.id, 0, 0)
            .await?
            .and_then(|slice| slice.total_length)
            .unwrap_or(0);
        let start = (total - FAILURE_LOG_CHARS).max(0);
        if let Some(content) =
            rg_db::ops::pipeline_ops::get_job_log_slice(db, job.id, start, FAILURE_LOG_CHARS)
                .await?
                .and_then(|slice| slice.content)
        {
            if !log.is_empty() {
                log.push('\n');
            }
            log.push_str(&content);
        }
    }
    let lines: Vec<&str> = log.lines().collect();
    let start = lines.len().saturating_sub(FAILURE_LOG_LINES);
    Ok(lines[start..].join("\n"))
}

/// How long a run may wait for a runner to take its job before it ends
/// `failed`, saying which runner it waited for (card_4e61d764c20c).
pub const RUNNER_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn no_runner_reason(labels: &[String]) -> String {
    let minutes = RUNNER_WAIT_LIMIT.as_secs() / 60;
    if labels.is_empty() {
        format!(
            "no runner took my job within {minutes} minutes: none is online that runs Docker jobs"
        )
    } else {
        format!(
            "no runner took my job within {minutes} minutes: none is online with the labels `{}`",
            labels.join("`, `")
        )
    }
}

/// End every active run whose pipeline settled without telling it — the server
/// went down in between, or the pipeline was cancelled behind the run's back — so
/// its token goes now rather than at the next [`recover`] tick. Returns how many it
/// ended; one that could not be ended does not hold up the others.
pub async fn settle_runs_of_settled_pipelines(
    db: &impl crate::db::DbPools,
    repo_root: &Path,
) -> Result<usize> {
    let pools = db.owned();
    let mut ended = 0;
    for run in rg_db::ops::agent_run_ops::active_runs(pools.read()).await? {
        let latest = rg_db::ops::agent_run_ops::attempts_of_run(pools.read(), run.id)
            .await?
            .into_iter()
            .last();
        if let Some(pipeline_id) = latest.and_then(|attempt| attempt.pipeline_id) {
            match pipeline_settled(&pools, repo_root, pipeline_id).await {
                Ok(true) => ended += 1,
                Ok(false) => {}
                Err(error) => tracing::error!(
                    run_id = run.id,
                    pipeline_id,
                    error = %format!("{error:#}"),
                    "an agent run's outcome could not be recorded; recovery will retry"
                ),
            }
        }
    }
    Ok(ended)
}

/// What one [`recover`] pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    /// Runs whose pipeline was queued by this pass.
    pub queued: usize,
    /// Runs this pass ended: no longer allowed, or past saving.
    pub ended: usize,
}

/// Bring every agent run back to what its row says (card_b391e92474a0).
///
/// - An active run that may not go on ends `cancelled`: agents are switched
///   off on this server, its bot's profile no longer allows it, its bot's
///   owner is disabled, or its bot or the person who started it may no longer
///   write to the repository.
/// - An active `queued` run, older than `min_age`, whose latest attempt no
///   pipeline carries is queued now: its assignment committed, and the request
///   that should have queued it did not get that far (a crash, a dropped
///   connection). A run already `running` that lost its pipeline ends
///   `failed`: restarting an agent halfway is not this pass's call.
/// - An active run whose job is over is told its outcome, and ends `failed` once
///   that could not be read for [`OUTCOME_WAIT_LIMIT`]. The first pass of a
///   server, which is the one with a `min_age` of zero, gives up on none: what it
///   needs may not be there yet.
///
/// Safe to run beside live requests: queueing is conditional on the attempt
/// naming no pipeline, in the pipeline's own transaction, and ending on the
/// run being active.
pub async fn recover(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    min_age: std::time::Duration,
) -> Result<Recovered> {
    let pools = db.owned();
    let mut recovered = Recovered::default();
    let cutoff = Utc::now() - chrono::Duration::from_std(min_age).unwrap_or_default();
    for run in rg_db::ops::agent_run_ops::active_runs(pools.read()).await? {
        match recover_run(&pools, launcher, &run, cutoff, min_age.is_zero()).await {
            Ok(RunRecovery::Queued) => recovered.queued += 1,
            Ok(RunRecovery::Ended) => recovered.ended += 1,
            Ok(RunRecovery::Untouched) => {}
            Err(error) => {
                tracing::error!(
                    run_id = run.id,
                    error = %format!("{error:#}"),
                    "an agent run could not be recovered; the next tick tries again"
                );
            }
        }
    }
    Ok(recovered)
}

enum RunRecovery {
    Queued,
    Ended,
    Untouched,
}

async fn recover_run(
    pools: &crate::db::Db,
    launcher: &AgentRunLauncher<'_>,
    run: &agent_run::Model,
    cutoff: chrono::DateTime<Utc>,
    first_pass: bool,
) -> Result<RunRecovery> {
    let read = pools.read();
    let bot = rg_db::ops::user_ops::find_by_id(read, run.bot_id).await?;
    let saved = match &bot {
        Some(bot) => profile::get(read, bot).await?,
        None => None,
    };
    // The setting changes only with a restart, so the first pass of the new
    // process is what stops the runs the old one left, waiting or at work.
    let reason = if launcher.enabled {
        withdrawn(read, run, bot.as_ref(), saved.as_ref()).await?
    } else {
        Some(SWITCHED_OFF.to_string())
    };
    if let Some(reason) = reason {
        return Ok(if stop_withdrawn(pools, run.id, &reason, None).await? {
            RunRecovery::Ended
        } else {
            RunRecovery::Untouched
        });
    }
    let (Some(bot), Some(saved)) = (bot, saved) else {
        return Ok(RunRecovery::Untouched);
    };
    let Some(attempt) = rg_db::ops::agent_run_ops::attempts_of_run(read, run.id)
        .await?
        .into_iter()
        .last()
    else {
        return Ok(RunRecovery::Untouched);
    };
    if let Some(pipeline_id) = attempt.pipeline_id {
        // Settled while nobody told the run (a cancel through the CI page, a
        // hook a restart cut off, a runner lost): its outcome is read now.
        if settle(pools, launcher.repo_root, pipeline_id, !first_pass).await? {
            return Ok(RunRecovery::Ended);
        }
        // Queued, and no runner took its job (card_4e61d764c20c).
        let waited_too_long = Utc::now()
            - chrono::Duration::from_std(RUNNER_WAIT_LIMIT).unwrap_or_default()
            > run.created_at;
        if run.status == "queued" && waited_too_long {
            let reason = no_runner_reason(&saved.runner_tags());
            if let Some(ended) = end_run(pools, run.id, "failed", &reason).await? {
                after_end(
                    pools,
                    ended,
                    format!("I could not start working on this: {reason}."),
                )
                .await;
                return Ok(RunRecovery::Ended);
            }
        }
        return Ok(RunRecovery::Untouched);
    }
    if run.created_at > cutoff {
        return Ok(RunRecovery::Untouched);
    }
    let give_up = |reason: &'static str| async move {
        if let Some(ended) = end_run(pools, run.id, "failed", reason).await? {
            after_end(
                pools,
                ended,
                format!("I could not finish working on this: {reason}."),
            )
            .await;
            return Ok(RunRecovery::Ended);
        }
        Ok::<_, anyhow::Error>(RunRecovery::Untouched)
    };
    if run.status != "queued" {
        return give_up("the run's pipeline is gone").await;
    }
    let Some(commit_sha) = run.commit_sha.clone() else {
        return give_up("the run's starting commit was not recorded").await;
    };
    let pull_request = match run.pull_request_id {
        Some(pr_id) => match rg_db::ops::pull_request_ops::find_by_id(read, pr_id).await? {
            Some(pr) => Some(pr),
            None => return give_up("its pull request is gone").await,
        },
        None => None,
    };
    let issue = match (&pull_request, run.issue_id) {
        (Some(_), _) => None,
        (None, Some(issue_id)) => match rg_db::ops::issue_ops::find_by_id(read, issue_id).await? {
            Some(issue) => Some(issue),
            None => return give_up("its issue is gone").await,
        },
        (None, None) => return give_up("its issue is gone").await,
    };
    let repository = rg_db::ops::repo_ops::find_by_id(read, run.repository_id)
        .await?
        .context("an agent run's repository is gone")?;
    let (owner, name) = crate::repo::service::repository_identity(read, repository.id).await?;
    let job = match runnable_job(launcher, &saved)? {
        Ok(job) => job,
        Err(refusal) => {
            let reason = refusal.message.clone();
            if let Some(ended) = end_run(pools, run.id, "failed", &reason).await? {
                after_end(pools, ended, reason).await;
                return Ok(RunRecovery::Ended);
            }
            return Ok(RunRecovery::Untouched);
        }
    };
    // What the queue reads of the plan; the task and the target are already
    // on the row.
    let ref_name = match (&pull_request, run.write_ref_prefix.as_deref()) {
        (Some(_), Some(branch)) => branch.to_string(),
        (Some(pr), None) => format!("refs/heads/{}", pr.head_branch),
        (None, _) => format!("refs/heads/{}", repository.default_branch),
    };
    let planned = PlannedRun {
        speaker: Speaker { bot, owner, name },
        repository_id: repository.id,
        actor_id: run.triggered_by,
        job,
        commit_sha,
        ref_name,
        runs_per_day: launcher.limits.runs_per_day(&saved),
        task: String::new(),
        target: RunTarget::Issue,
    };
    let place = match (&pull_request, &issue) {
        (Some(pr), _) => Place::PullRequest(pr),
        (None, Some(issue)) => Place::Issue(issue),
        (None, None) => return give_up("its issue is gone").await,
    };
    tracing::info!(
        run_id = run.id,
        attempt_id = attempt.id,
        "queueing an agent run whose assignment committed but whose pipeline was never created"
    );
    Ok(
        match enqueue(pools, launcher, &planned, place, run.id, attempt.id).await {
            AssignmentOutcome::Started { .. } => RunRecovery::Queued,
            AssignmentOutcome::NoLongerWaiting { .. } => RunRecovery::Untouched,
            _ => RunRecovery::Ended,
        },
    )
}

// ── Saying it ──────────────────────────────────────────────────────────────

pub(super) async fn refuse(
    pools: &crate::db::Db,
    speaker: &Speaker,
    place: Place<'_>,
    actor_id: Option<i64>,
    refusal: &Refusal,
) {
    record_refusal(pools, speaker, place, actor_id, refusal).await;
    say(pools, speaker, place, refusal.message.clone()).await;
}

/// The audit half of [`refuse`], for a refusal the bot does not say out loud
/// (a mention by someone who cannot start it).
pub(super) async fn record_refusal(
    pools: &crate::db::Db,
    speaker: &Speaker,
    place: Place<'_>,
    actor_id: Option<i64>,
    refusal: &Refusal,
) {
    let repo_id = match place {
        Place::Issue(issue) => issue.repo_id,
        Place::PullRequest(pr) => pr.repo_id,
    };
    tracing::info!(
        repo_id,
        number = place.number(),
        bot = %speaker.bot.username,
        reason = refusal.reason,
        "a request to a bot started no agent run"
    );
    record(
        pools.write(),
        actor_id,
        "agent.run_refused",
        repo_id,
        serde_json::json!({
            "reason": refusal.reason,
            "bot": speaker.bot.username,
            place.audit_key(): place.number(),
        }),
    )
    .await;
}

/// The bot says `body` at `place`: a comment on the issue, or a comment
/// review on the pull request — the conversation a pull request has.
pub(super) async fn say(pools: &crate::db::Db, speaker: &Speaker, place: Place<'_>, body: String) {
    let said = match place {
        Place::Issue(issue) => crate::issue::service::add_comment(
            pools,
            issue.repo_id,
            issue.number,
            speaker.bot.id,
            body,
        )
        .await
        .map(|_| ()),
        Place::PullRequest(pr) => crate::review::service::submit_review(
            pools,
            pr.repo_id,
            pr.number,
            speaker.bot.id,
            crate::review::service::ReviewAction::Comment,
            Some(body),
            None,
        )
        .await
        .map(|_| ()),
    };
    if let Err(error) = said {
        tracing::warn!(
            number = place.number(),
            bot = %speaker.bot.username,
            error = %format!("{error:#}"),
            "the bot could not say what became of its agent run"
        );
    }
}

async fn record(
    db: &DatabaseConnection,
    actor_id: Option<i64>,
    action: &str,
    repo_id: i64,
    details: serde_json::Value,
) {
    let actor = match actor_id {
        Some(id) => crate::audit::AuditActor::resolve_after_the_fact(db, id).await,
        None => crate::audit::AuditActor::none(),
    };
    crate::audit::record(
        db,
        &actor,
        action,
        Some("repo"),
        Some(repo_id),
        None,
        None,
        Some(details),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_may_write_its_bots_branches_and_nothing_else() {
        assert!(prefix_is_the_bots("bot", "refs/heads/agent/bot/"));
        assert!(prefix_is_the_bots("bot", "refs/heads/agent/bot/7-fix"));
        for other in [
            "refs/heads/main",
            "refs/heads/agent/",
            "refs/heads/agent/bot",
            "refs/heads/agent/bot/7-fix/",
            "refs/heads/agent/bot-two/",
            "refs/heads/agent/other/1",
            "refs/tags/agent/bot/1",
            "",
        ] {
            assert!(!prefix_is_the_bots("bot", other), "{other} was admitted");
        }
    }

    #[test]
    fn the_run_tools_hold_nothing_that_merges_approves_or_edits_issues() {
        for refused in [
            "merge_pr",
            "update_pr",
            "create_review",
            "update_issue",
            "set_issue_labels",
            "create_issue",
            "request_reviewers",
            "retry_pipeline",
            "cancel_pipeline",
        ] {
            assert!(!RUN_MCP_TOOLS.contains(&refused), "{refused} is a run tool");
        }
    }

    /// card_231f9eb28ee3: a pull request recorded as a run's result counts
    /// only if the run could have opened it.
    #[test]
    fn only_the_runs_own_pull_request_counts_as_its_result() {
        let now = Utc::now();
        let run = agent_run::Model {
            id: 1,
            bot_id: 7,
            repository_id: 3,
            issue_id: Some(4),
            pull_request_id: None,
            iteration: 1,
            triggered_by: 2,
            trigger_key: "k".into(),
            status: "running".into(),
            active: Some(true),
            result_pull_request_id: Some(9),
            failure_reason: None,
            write_ref_prefix: Some("refs/heads/agent/bot/".into()),
            commit_sha: None,
            task: None,
            review_cursor: None,
            answers_question_id: None,
            answer_comment_id: None,
            created_at: now,
            finished_at: None,
        };
        let pr = |repo_id: i64, author_id: i64, head: &'static str, fork: Option<i64>| {
            (repo_id, author_id, head, fork)
        };
        let counts =
            |run: &agent_run::Model, (repo, author, head, fork): (i64, i64, &str, Option<i64>)| {
                opened_by_the_run(run, repo, author, head, fork)
            };
        assert!(counts(&run, pr(3, 7, "agent/bot/4-fix", None)));
        for (case, other) in [
            ("another repository", pr(5, 7, "agent/bot/4-fix", None)),
            ("another author", pr(3, 2, "agent/bot/4-fix", None)),
            ("a branch outside the prefix", pr(3, 7, "main", None)),
            ("the bare prefix", pr(3, 7, "agent/bot", None)),
            ("a fork's branch", pr(3, 7, "agent/bot/4-fix", Some(8))),
        ] {
            assert!(!counts(&run, other), "{case} counted");
        }
        let mut iteration = run.clone();
        iteration.write_ref_prefix = Some("refs/heads/agent/bot/4-fix".into());
        assert!(counts(&iteration, pr(3, 7, "agent/bot/4-fix", None)));
        assert!(!counts(&iteration, pr(3, 7, "agent/bot/4-fix2", None)));
    }

    #[test]
    fn the_instance_ceilings_cap_what_a_profile_asks_for() {
        let saved = SavedProfile {
            profile: rg_db::entities::agent_profile::Model {
                id: 1,
                bot_id: 2,
                enabled: true,
                preset: "custom".into(),
                image: Some("img".into()),
                command: Some("cmd".into()),
                runner_tags: None,
                model_key_encrypted: None,
                timeout_secs: 3600,
                max_runs_per_day: 20,
                max_iterations: 5,
                can_create_issues: false,
                max_issues_per_run: 10,
                egress_allow: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            repository_ids: vec![3],
        };
        let generous = AgentLimits::default();
        assert_eq!(generous.runs_per_day(&saved), 20);
        assert_eq!(generous.timeout_secs(&saved), 3600);
        let tight = AgentLimits {
            max_runs_per_day: 3,
            max_timeout_secs: 600,
        };
        assert_eq!(tight.runs_per_day(&saved), 3);
        assert_eq!(tight.timeout_secs(&saved), 600);
    }

    #[test]
    fn a_profile_withdraws_a_run_it_no_longer_allows() {
        let mut saved = SavedProfile {
            profile: rg_db::entities::agent_profile::Model {
                id: 1,
                bot_id: 2,
                enabled: true,
                preset: "custom".into(),
                image: None,
                command: None,
                runner_tags: None,
                model_key_encrypted: None,
                timeout_secs: 60,
                max_runs_per_day: 1,
                max_iterations: 1,
                can_create_issues: false,
                max_issues_per_run: 10,
                egress_allow: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            repository_ids: vec![3],
        };
        assert_eq!(withdrawn_by_profile(Some(&saved), 3), None);
        assert!(withdrawn_by_profile(Some(&saved), 4).is_some());
        assert!(withdrawn_by_profile(None, 3).is_some());
        saved.profile.enabled = false;
        assert!(withdrawn_by_profile(Some(&saved), 3).is_some());
    }
}
