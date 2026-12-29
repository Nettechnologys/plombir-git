//! CI/CD business logic and utilities.

pub mod cron;
pub mod embedded_runners;
pub mod environment_url;
pub mod event_payload;
pub mod log_write_queue;
mod push_limit;
pub mod schedule;
pub mod tool_caches;
pub mod workspaces;

pub(crate) use push_limit::{fail_left_out, may_be_left_out};
pub use push_limit::{publish_left_out, PushPipelines, MAX_PIPELINES_PER_PUSH, NO_COMMIT};

use anyhow::{Context, Result};
use sea_orm::{DatabaseConnection, TransactionTrait};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

/// Instance-wide fallback for a CI job with no declared timeout: one hour.
///
/// Both embedded and external runners consume this value through the process
/// configuration. Keeping the fallback below `rg-cli` and `rg-ci` gives the
/// workspace one authority instead of two literals that can drift apart.
pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 3600;

/// What the in-process runner answers to when the operator has not said.
///
/// A label on a job — a native `tags:` or a workflow's `runs-on:` — asks for a
/// runner that carries it. The in-process runner is not registered and carried
/// no labels at all, so nothing could ever match and nothing ever asked: it ran
/// whatever it was handed, including the `runs-on: my-gpu-box` written to keep
/// the job off this very machine (card_4f7703a8b575).
///
/// An empty list would have been the honest description of that runner and the
/// wrong default: `runs-on:` is mandatory syntax in an Actions workflow, so
/// nearly every file carries one of the `ubuntu-*` spellings as boilerplate
/// rather than as a routing decision, and refusing those would refuse the
/// Actions engine outright on upgrade. Those spellings are what this list
/// claims, plus `self-hosted` — an in-process runner is precisely what that
/// word means.
///
/// Nothing else is claimed, deliberately, and that includes the labels that
/// would describe the machine truthfully — `linux`, `x64`. Reading them off the
/// build target would make the default correct and undocumentable in the same
/// stroke: the shipped templates state their built-in defaults literally and
/// `every_default_the_shipped_configs_offer_is_the_value_the_code_produces`
/// holds them to it, so a value that differs between an x86 and an ARM build of
/// the same release is one no template can state. An operator whose file says
/// `runs-on: [self-hosted, linux, x64]` adds those two labels to
/// `ci.runner_labels`, which is the machine saying what it is — the answer this
/// setting exists to record.
pub fn default_runner_labels() -> Vec<String> {
    DEFAULT_RUNNER_LABELS
        .iter()
        .map(|l| l.to_string())
        .collect()
}

/// The literal behind [`default_runner_labels`], spelled once so the shipped
/// configs can state it.
pub const DEFAULT_RUNNER_LABELS: [&str; 5] = [
    "self-hosted",
    "ubuntu-latest",
    "ubuntu-24.04",
    "ubuntu-22.04",
    "ubuntu-20.04",
];

/// Smallest per-job CI timeout a config may declare, in seconds.
pub const JOB_TIMEOUT_MIN_SECS: i64 = 1;

/// Largest per-job CI timeout a config may declare, in seconds (24 hours).
pub const JOB_TIMEOUT_MAX_SECS: i64 = 86_400;

/// Grace window added to a job's execution timeout when minting its
/// `CI_JOB_TOKEN`, so the token outlives the run it was issued for.
const CI_JOB_TOKEN_GRACE_SECS: i64 = 300;

/// Floor for a `CI_JOB_TOKEN` lifetime: a one-second job still has to fetch its
/// sources and report back.
const CI_JOB_TOKEN_MIN_LIFETIME_SECS: i64 = 60;

/// The event name a manual pipeline run carries.
///
/// `pipeline.trigger_type` is not a label for the database — it is the event
/// the workflow matcher is asked about, and the same string reaches the job as
/// `CI_EVENT` / `${{ github.event_name }}`. The Run button used to invent
/// `"manual"`, which no `on:` clause can name, so for a repository whose CI
/// lives in `.gitea/workflows/` it always answered "no workflow is triggered by
/// event manual" — for a completely valid file (card_e87a1b6f9633).
/// `workflow_dispatch` is what that event is called everywhere else.
pub const WORKFLOW_DISPATCH_EVENT: &str = "workflow_dispatch";

/// Directories holding Actions workflow files, relative to the repo root, in
/// the order they are looked for.
///
/// The first one a commit has is the one read, and the others are not merged
/// in — Forgejo's `ListWorkflows` order, which is Gitea's `WorkflowDirs` with
/// Forgejo's own directory in front. A repository brought over from Forgejo or
/// GitHub runs its `.forgejo/workflows` or `.github/workflows` as it is
/// (card_ee0b5e755a56); one that has several runs only the first, so a
/// workflow kept for GitHub's own runners never starts here by surprise.
///
/// Here rather than in `rg-ci`, which reads them, so the import receipt can
/// tell a repository whose CI will not run here from one whose CI will by the
/// same list the engine uses (card_5e13b87a247f).
pub const WORKFLOW_DIRS: [&str; 3] = [
    ".forgejo/workflows",
    ".gitea/workflows",
    ".github/workflows",
];

/// The native CI file, read when a commit has none of [`WORKFLOW_DIRS`].
pub const NATIVE_CI_FILES: [&str; 1] = [".plombir-git-ci.yml"];

/// Largest `workflow_dispatch` input map a manual run may carry, counted as the
/// JSON document `pipelines.dispatch_inputs` stores.
///
/// The column is `TEXT`, which MySQL caps at 65 535 bytes; SQLite and
/// PostgreSQL take more, so without a ceiling of our own one oversized value
/// was a `201` on two backends and a `500` (`1406 Data too long`) on the third
/// (card_2a0f4ba3b59d). The number is the column's, and it also matches the
/// 65 535 characters GitHub allows a dispatch payload. It is counted after
/// serialization because escaping is what grows: a quote or a control
/// character takes two to six bytes in the stored document.
pub const MAX_DISPATCH_INPUTS_JSON_BYTES: usize = 65_535;

/// Refuse a `workflow_dispatch` input map that would not fit the column the
/// pipeline row keeps it in, naming the input that takes the most room.
///
/// This is a request problem the caller can fix, so it is an
/// [`crate::error::InvalidRequest`], never a storage failure.
pub fn validate_dispatch_inputs_size(
    inputs: &std::collections::HashMap<String, String>,
) -> anyhow::Result<()> {
    let stored = serde_json::to_string(inputs).map_err(anyhow::Error::from)?;
    ensure_dispatch_inputs_fit(inputs, stored.len())
}

/// [`validate_dispatch_inputs_size`] for a caller that already holds the
/// serialized document, so it is measured once and stored as measured.
pub fn ensure_dispatch_inputs_fit(
    inputs: &std::collections::HashMap<String, String>,
    stored_bytes: usize,
) -> anyhow::Result<()> {
    if stored_bytes <= MAX_DISPATCH_INPUTS_JSON_BYTES {
        return Ok(());
    }
    let largest = inputs
        .iter()
        .max_by(|(left_name, left), (right_name, right)| {
            left.len()
                .cmp(&right.len())
                // Deterministic among equals, so the message is stable.
                .then_with(|| right_name.cmp(left_name))
        })
        .map(|(name, value)| format!("; the largest is input '{name}' ({} bytes)", value.len()))
        .unwrap_or_default();
    Err(crate::error::invalid_request(format!(
        "workflow_dispatch inputs take {stored_bytes} bytes as stored, more than the \
         {MAX_DISPATCH_INPUTS_JSON_BYTES} a pipeline can keep{largest}"
    )))
}

/// The event name a published release pipeline is created under.
pub const RELEASE_EVENT: &str = "release";

/// Activity types satisfied by a single release publication (comma-separated
/// for matching against `release.types:` while emitting one pipeline; the first
/// token is the primary `github.event.action`).
pub const RELEASE_ACTION_DIRECT: &str = "published,created,released";
pub const RELEASE_ACTION_DIRECT_PRERELEASE: &str = "published,created,prereleased";
pub const RELEASE_ACTION_FROM_DRAFT: &str = "published,released";
pub const RELEASE_ACTION_FROM_DRAFT_PRERELEASE: &str = "published";

/// Every event a pipeline may be created under.
///
/// The vocabulary is `Workflow::matches_event`'s, not this list's — the list
/// exists so that a producer inventing a name of its own is caught by
/// `every_event_a_pipeline_is_created_under_is_one_a_workflow_can_declare` in
/// `rg-ci` rather than by a user wondering why their workflow never ran. Three
/// producers have already made exactly that mistake (`suggestion`, `manual`,
/// `retry`), and each failed the same way: a workflow file that is perfectly
/// valid, and no pipeline.
pub const PIPELINE_EVENTS: [&str; 6] = [
    "push",
    crate::pull_request::ci::PULL_REQUEST_EVENT,
    "merge_group",
    RELEASE_EVENT,
    WORKFLOW_DISPATCH_EVENT,
    SCHEDULE_EVENT,
];

/// The event an agent run's pipeline is created under (ADR-0001 D1).
///
/// Deliberately **not** one of [`PIPELINE_EVENTS`]. That list is what a
/// workflow may declare in `on:`, and a workflow that could declare
/// `on: agent_run` would put the repository's own jobs — with its CI secrets —
/// next to code an agent was steered to write. An agent run's pipeline is built
/// by the server from the bot's profile ([`CiTrigger::enqueue_agent_run`]) and
/// never asks a workflow file anything, so the name only labels the row: CI
/// secrets are withheld from it, and a retry refuses it.
pub const AGENT_RUN_EVENT: &str = rg_db::ops::pipeline_ops::AGENT_RUN_TRIGGER;

/// How both runners say a job outran its time limit (`rg_process`).
pub use rg_process::event_context::env_vars_from_event;
pub use rg_process::live_log::{LIVE_LOG_IS_FULL, MAX_LIVE_LOG_BYTES};
pub use rg_process::{job_timed_out_message, JOB_TIMED_OUT_PREFIX};

/// Whether a job of a pipeline created under `trigger_type` is handed the
/// repository's CI credentials: its CI secrets and a `CI_JOB_TOKEN`, with the
/// `CI_OIDC_TOKEN_URL` that token is exchanged at for a workload identity.
///
/// Every pipeline is, except an agent run's (ADR-0001 D5): it runs a command
/// steered by text anybody may have written into an issue, so it gets its
/// model key and its own token and nothing of the repository's. A job token
/// would speak for the pipeline's ref — a workload identity for `main` that a
/// cloud role trusts, or a read of the repository's packages — so it is
/// withheld like a secret. Both runners ask this before they read a secret or
/// mint a token, and the server asks it again before it honours one
/// (`ci_job_binding`), so none of them can forget it alone.
pub fn receives_ci_secrets(trigger_type: &str) -> bool {
    trigger_type != AGENT_RUN_EVENT
}

/// Whether a pipeline created under `trigger_type` says anything about the
/// commit it ran on — whether it is CI at all.
///
/// Every pipeline does, except an agent run's: its one job is the agent, and
/// its status is whether the agent did its work. So its success evaluates no
/// merge of that commit, just as no status check is looked up in it
/// (`rg_db::ops::pipeline_ops::find_latest_by_repo_and_commit`,
/// card_569b140e762a).
pub fn checks_the_commit(trigger_type: &str) -> bool {
    trigger_type != AGENT_RUN_EVENT
}

/// Whether what waits to be merged is looked at again, now that `pipeline` has
/// come to its status.
///
/// They are whatever that status is, once nothing more happens to the pipeline by
/// itself. A rule that names its checks may be content with a pipeline that ran
/// nothing, or with the one job it names of a branch's pipeline that failed, was
/// canceled or waits for a person; and the merge queue goes on after any of them.
/// Whether a merge may take place is for the rule to say, not for this.
pub fn moves_waiting_merges(pipeline: &rg_db::entities::pipeline::Model) -> bool {
    matches!(
        pipeline.status.as_str(),
        "success" | "failed" | "canceled" | "skipped" | "manual" | "waiting_approval"
    ) && checks_the_commit(&pipeline.trigger_type)
}

/// The event a cron tick of `on: schedule` runs a workflow under.
///
/// Produced by [`schedule`] alone, once per tick of one `- cron:` entry of one
/// workflow file on the repository's default branch.
pub const SCHEDULE_EVENT: &str = "schedule";

/// Which `- cron:` entry of which workflow file a scheduled run is for.
///
/// A tick belongs to one entry of one file: two workflows that both declare
/// `0 3 * * *` are two runs on GitHub, and a workflow with two entries is
/// triggered by each of them separately — `github.event.schedule` says which.
/// So the trigger has to be told both, and the matcher selects exactly that
/// file and that entry rather than every workflow that declares `schedule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledRun<'a> {
    /// The workflow's file name under the commit's workflow directory
    /// (`.gitea/workflows/`, or `.github/workflows/` without it), e.g. `nightly.yml`.
    pub workflow: &'a str,
    /// The `- cron:` value exactly as the file spells it.
    pub cron: &'a str,
}

/// The `on: schedule` entries one workflow file declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowSchedule {
    /// The file name under the commit's workflow directory.
    pub workflow: String,
    pub entries: Vec<ScheduleEntry>,
}

/// One entry of `on: schedule`, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleEntry {
    /// Already accepted by [`cron::CronSchedule::parse`].
    pub cron: String,
    /// The [`cron::TimeZone::name`] of the zone, however the file spells it: the same
    /// entry in other letters is the same entry. UTC without one.
    pub timezone: Option<String>,
}

impl ScheduleEntry {
    /// What the entry is known by in the ledger of ticks: two entries with one `cron` in
    /// two zones are two. No `cron` ends with the name of a zone, for it would have six
    /// fields.
    pub fn key(&self) -> String {
        match &self.timezone {
            Some(timezone) => format!("{} {timezone}", self.cron.trim_end()),
            None => self.cron.clone(),
        }
    }
}

/// A valid CI definition selected no work for this ref.
///
/// This is deliberately distinct from [`crate::error::InvalidRequest`]. An
/// `only:` filter excluding every job is an ordinary outcome for automatic
/// push, pull-request, and merge-group producers: they publish no pipeline.
/// Manual and retry requests still need a useful `400`, so the HTTP boundary
/// classifies this marker separately instead of turning it into a visible
/// configuration-failure graph.
///
/// The same holds for `.gitea/workflows/` files none of which is triggered by
/// the event ([`NoMatchingCiJobs::untriggered`]): a repository whose one
/// workflow says `on: pull_request` has nothing to run on a push, which is what
/// Gitea and GitHub do with it. Reported as a configuration failure, every push
/// to a pull request's branch published a red `push` pipeline on the head —
/// after the pull request's own run, so the merge gate read it as the latest
/// verdict and refused a green pull request (card_1d3af3ad4f55).
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct NoMatchingCiJobs {
    pub ref_name: String,
    reason: String,
}

/// A pipeline that is recorded, but could not be started. It is there: whoever asked
/// for it does not ask again. In the chain of the error that says why.
#[derive(Debug, thiserror::Error)]
#[error("pipeline {pipeline_id} is recorded, but could not be started")]
pub struct PipelineNotStarted {
    pub pipeline_id: i64,
}

/// An agent run's attempt waits for no pipeline: its run ended before it was
/// queued, or another request queued it first. [`CiTrigger::enqueue_agent_run`]
/// writes nothing then, and nothing went wrong with the run.
#[derive(Debug, thiserror::Error)]
#[error("agent run attempt {attempt_id} has ended or is already carried by a pipeline")]
pub struct AttemptNotWaiting {
    pub attempt_id: i64,
}

/// The merge group a run was to be started for is not the one its queue entry stands at
/// any more, and the pipeline of the one that is shares its `concurrency.group`. Nothing
/// was written.
#[derive(Debug, thiserror::Error)]
#[error("no pipeline for {commit_sha}: {reason}")]
pub struct MergeGroupOutdated {
    pub commit_sha: String,
    pub reason: String,
}

/// Another request has let this withheld push run
/// ([`CiTrigger::trigger_withheld_push`]). Nothing was written; what that one
/// started is in [`rg_db::ops::withheld_push_ops`].
#[derive(Debug, thiserror::Error)]
#[error("the withheld push of {commit_sha} to {ref_name} has been let run already")]
pub struct WithheldPushTaken {
    pub ref_name: String,
    pub commit_sha: String,
}

impl WithheldPushTaken {
    /// Claim the push in `tx`, the transaction that publishes its pipeline, or
    /// fail with this error.
    pub async fn unless_claimed(
        tx: &impl sea_orm::ConnectionTrait,
        repo_id: i64,
        ref_name: &str,
        commit_sha: &str,
    ) -> Result<()> {
        if rg_db::ops::withheld_push_ops::claim(tx, repo_id, ref_name, commit_sha).await? {
            return Ok(());
        }
        Err(anyhow::Error::new(Self {
            ref_name: ref_name.to_string(),
            commit_sha: commit_sha.to_string(),
        }))
    }
}

impl NoMatchingCiJobs {
    /// Every job of a native config was excluded by `only:`.
    pub fn new(ref_name: impl Into<String>) -> Self {
        let ref_name = ref_name.into();
        Self {
            reason: format!(
                "no CI jobs match ref '{ref_name}'; every configured job was excluded by `only:`"
            ),
            ref_name,
        }
    }

    /// Workflows exist, but none is triggered by this event, and there is no
    /// native config to fall back to. `reason` names the event and the ref, so
    /// a manual run or retry is told which `on:` to fix.
    pub fn untriggered(ref_name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            ref_name: ref_name.into(),
            reason: reason.into(),
        }
    }
}

/// Variables whose values belong to the pipeline runner, never to a committed
/// job variable or a repository secret.
///
/// Both the embedded runner and the external-runner API inject this vocabulary.
/// Keeping one list prevents a new built-in from being protected on one path
/// while a user-controlled value can still replace it on the other.
pub const BUILTIN_CI_VARIABLES: [&str; 40] = rg_process::job_environment::RUNNER_OWNED_VARIABLES;

/// What the jobs and the calls a job needs left, by the alias it reads them with.
/// The inner `Err` is why what a call left cannot be read.
pub async fn needed_jobs(
    db: &impl sea_orm::ConnectionTrait,
    pipeline_id: i64,
    needs: &std::collections::BTreeMap<String, String>,
    calls: &NeededCalls,
) -> anyhow::Result<Result<std::collections::BTreeMap<String, NeededJob>, String>> {
    let read =
        rg_db::ops::pipeline_step_ops::needs_context(db, pipeline_id, &calls.reads(needs)).await?;
    let read = read
        .into_iter()
        .map(|(alias, needed)| {
            let needed = NeededJob {
                result: needed.result,
                outputs: needed.outputs,
            };
            (alias, needed)
        })
        .collect();
    Ok(calls.fill(read))
}

/// The runner protocol of the step model, for the HTTP layer that hands jobs
/// out — see [`rg_process::ci_steps::STEPS_PROTOCOL`].
pub use rg_process::artifact_files::MAX_ARTIFACTS_PER_JOB;
pub use rg_process::ci_steps::{
    is_a_mark, reads_too_much_of_needs, takes_an_output, NeededCalls, NeededJob,
    ARTIFACTS_PROTOCOL, BUILT_IN_CONDITIONS_PROTOCOL, BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL,
    CACHES_PROTOCOL, COMPOSITE_FILES_PROTOCOL, DOLLAR_PLACEHOLDER, EGRESS_PROTOCOL,
    ENVIRONMENT_URL, JS_ACTIONS_PROTOCOL, MAX_JOB_OUTPUT_BYTES, RUNNER_PROTOCOL_HEADER,
    SCOPED_SECRETS_PROTOCOL, SERVICES_PROTOCOL, STEPS_PROTOCOL, TEXT_OUTPUTS_PROTOCOL,
};
pub use rg_process::kept_files::{
    cache_paths_version, check_actions_artifact_name, check_actions_cache_key,
    check_actions_cache_restore_keys,
};

/// How an external runner names its jobs and their attempts, for the HTTP layer
/// — see [`rg_process::ci_steps::HELD_JOBS_PROTOCOL`].
pub use rg_process::claimed_job::{
    parse_held_jobs, ClaimedJob, CONTAINERS_ONLY_HEADER, HELD_JOBS_HEADER, JOB_ATTEMPT_HEADER,
};

/// Which waiting jobs a runner that runs jobs only in containers has an image for,
/// for the HTTP layer — see [`rg_process::label_images`].
pub use rg_process::label_images::{parse_image_labels, IMAGE_LABELS_HEADER};

/// [`rg_process::ci_steps::ActionStep::using`] of a composite action's step
/// that has the action's files beside it.
pub const COMPOSITE_ACTION_USING: &str = rg_process::ci_steps::ActionStep::COMPOSITE;

/// What a native `.plombir-git-ci.yml` job's `CI_JOB_TOKEN` may do: read the
/// repository and its packages, and be exchanged for a workload-identity token
/// at `CI_OIDC_TOKEN_URL`. The format has no way to ask for less or more.
pub const NATIVE_JOB_TOKEN_SCOPES: &str = "repo:read packages:read id-token:write";

/// What an Actions job's token may do when its workflow declares no
/// `permissions:` — GitHub's restricted default: read the repository and its
/// packages, and no workload identity, which takes `id-token: write`.
pub const DEFAULT_ACTIONS_JOB_TOKEN_SCOPES: &str = "repo:read packages:read";

/// The directory under the repository root that holds the archives of the
/// JavaScript actions' files runners fetch: one tar per (repository, commit,
/// directory), named by its key. Written when a workflow is read, served to
/// the external runner by `GET /runners/{id}/jobs/{job_id}/actions/{key}`.
pub const ACTION_ARCHIVES_DIR: &str = "_ci_action_archives";

/// The scope a job token needs to be exchanged at `/ci/oidc/token`.
pub const ID_TOKEN_SCOPE: &str = "id-token:write";

pub fn is_builtin_ci_variable(name: &str) -> bool {
    BUILTIN_CI_VARIABLES.contains(&name)
}

/// `github.ref_name` of a ref — `CI_REF_NAME` in its jobs. See
/// [`rg_process::ci_condition::ref_name_short`].
pub use rg_process::ci_condition::{
    answered_otherwise_before, calls_hash_files, end_of_expression, names as names_in_condition,
    readable_before, reads_event_context, reads_runner_os, ref_name_short, same_name,
};

/// `github.head_ref` and `github.base_ref` of a run — `CI_HEAD_REF` and
/// `CI_BASE_REF` in its jobs: the branch a pull request comes from and the one
/// it targets, by short name.
///
/// Both are `''` for every other event, as on GitHub. That includes a merge
/// group, whose row records a `base_branch` too — the branch its `on:` filters
/// are matched against — which is why the event decides here rather than the
/// presence of the column.
pub fn pull_request_refs<'a>(
    trigger_type: &str,
    head_branch: Option<&'a str>,
    base_branch: Option<&'a str>,
) -> (&'a str, &'a str) {
    if trigger_type == crate::pull_request::ci::PULL_REQUEST_EVENT {
        (head_branch.unwrap_or(""), base_branch.unwrap_or(""))
    } else {
        ("", "")
    }
}

/// The outcome a runner may report for a job it took.
///
/// `pipeline_job.status` is a string column whose domain was expressed nowhere:
/// the writer declared it in a comment (`status: String, // success | failure |
/// error`) and the readers spelled out literal lists. So
/// `POST /runners/{id}/jobs/{job_id}/finish` with `{"status":"succes"}` answered
/// `200 OK`, stored the typo, and every later roll-up read it as "still
/// running" — the stage and the pipeline hung in `running` forever, required
/// checks on the PR never unblocked, and nothing anywhere logged a problem
/// (card_39bf6a755499).
///
/// Deliberately narrower than the column: `skipped` and `canceled` are the
/// server's own words for work it decided not to run, and a runner reporting
/// them would be describing a decision it did not make — the same line
/// `mirror.status` draws between the operator's switch and the sweep's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Success,
    /// Reported as `failed` or as `failure`, which the bundled runner sent for
    /// as long as it was the only external one. Stored as `failed` either way,
    /// what the embedded runner writes: a job reads the same whichever runner
    /// executed it.
    Failed,
    /// The job could not be executed at all (no image, timeout, runner fault),
    /// as opposed to a job that ran and came back non-zero.
    Error,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Error => "error",
        }
    }

    /// Parse an outcome reported over the runner API.
    ///
    /// The error is [`crate::error::invalid_request`], the one type
    /// `AppError::from` turns into a `400`, and its message states the rule
    /// without echoing the input back.
    pub fn parse_runner_report(status: &str) -> Result<Self> {
        match status {
            "success" => Ok(Self::Success),
            "failed" | "failure" => Ok(Self::Failed),
            "error" => Ok(Self::Error),
            _ => Err(crate::error::invalid_request(
                "invalid job status: a runner reports one of success, failure, failed, error \
                 (`skipped` and `canceled` are decided by the server, not reported)",
            )),
        }
    }
}

/// Whether a declared per-job timeout falls inside the accepted range.
///
/// The single authority for that range. It used to be spelled out separately in
/// the validator, in both runner paths and in both token-minting call sites —
/// five copies that disagreed on what an out-of-range value means, which is how
/// the same persisted number could become "one hour" in one runner and "one
/// second" in the other.
pub fn job_timeout_in_range(secs: i64) -> bool {
    (JOB_TIMEOUT_MIN_SECS..=JOB_TIMEOUT_MAX_SECS).contains(&secs)
}

/// Resolve the execution timeout of a single job, in seconds (`0` = unbounded,
/// the documented meaning of `timeouts.job_secs = 0`).
///
/// `declared` is the value persisted on the job row. `validate_execution_semantics`
/// refuses to create a job outside [`job_timeout_in_range`], so the out-of-range
/// arm is unreachable from any accepted config — but it is what a corrupt or
/// hand-edited row hits, and it must not pass silently: swapping a declared
/// timeout for the server default changes how long the job may run, which is
/// exactly the kind of substitution that used to leave no trace anywhere.
pub fn resolve_job_timeout_secs(job_id: i64, declared: Option<i64>, default_secs: u64) -> u64 {
    let fallback = default_secs.min(JOB_TIMEOUT_MAX_SECS as u64);
    match declared {
        None => fallback,
        Some(secs) if job_timeout_in_range(secs) => u64::try_from(secs).unwrap_or(fallback),
        Some(secs) => {
            tracing::warn!(
                job_id,
                declared_timeout_seconds = secs,
                effective_timeout_seconds = fallback,
                "persisted CI job timeout is outside {}..={} seconds; falling back to the server default",
                JOB_TIMEOUT_MIN_SECS,
                JOB_TIMEOUT_MAX_SECS
            );
            fallback
        }
    }
}

/// The deadline handed to an out-of-process runner, which has no notion of an
/// unbounded job: the wire field is always a positive number of seconds.
///
/// `timeouts.job_secs = 0` documents "no timeout" for the embedded runner. The
/// dispatch path used to push that zero through a `clamp(1, …)`, so on such an
/// instance every job sent to an external runner was killed one second in —
/// "unlimited" read as its exact opposite. Unbounded maps to the same 24h
/// ceiling a job may declare for itself.
pub fn dispatched_job_timeout_secs(execution_timeout_secs: u64) -> i64 {
    if execution_timeout_secs == 0 {
        return JOB_TIMEOUT_MAX_SECS;
    }
    i64::try_from(execution_timeout_secs)
        .unwrap_or(JOB_TIMEOUT_MAX_SECS)
        .clamp(JOB_TIMEOUT_MIN_SECS, JOB_TIMEOUT_MAX_SECS)
}

/// Lifetime for the `CI_JOB_TOKEN` handed to a job whose execution timeout is
/// `execution_timeout_secs` (`0` = unbounded).
///
/// An unbounded job used to mint a token good for six minutes, because `0` was
/// pushed through a `clamp(60, …)` that read it as "one minute" rather than as
/// "no limit". The ceiling is the same 24 hours a declared timeout may ask for.
pub fn ci_job_token_ttl_secs(execution_timeout_secs: u64) -> i64 {
    let execution = if execution_timeout_secs == 0 {
        JOB_TIMEOUT_MAX_SECS
    } else {
        i64::try_from(execution_timeout_secs)
            .unwrap_or(JOB_TIMEOUT_MAX_SECS)
            .min(JOB_TIMEOUT_MAX_SECS)
    };
    execution.max(CI_JOB_TOKEN_MIN_LIFETIME_SECS) + CI_JOB_TOKEN_GRACE_SECS
}

/// Parameters for triggering a CI pipeline.
///
/// M-14: Moved from `rg-ci` to `rg-core` so that `rg-http` can depend
/// only on `rg-core` for CI types, removing the direct `rg-http → rg-ci`
/// dependency.
pub struct TriggerPipelineParams<'a> {
    pub db: &'a DatabaseConnection,
    /// The directory every repository on this instance lives under: where the
    /// embedded runner keeps workspaces, caches and artifacts, and the root
    /// the HTTP side reads them back from. Passed by the producer, which built
    /// `repo_path` from it, rather than guessed back out of `repo_path`
    /// (card_a3fbb5635ad1).
    pub repo_root: &'a Path,
    pub repo_path: &'a Path,
    pub repo_id: i64,
    pub commit_sha: &'a str,
    pub ref_name: &'a str,
    pub trigger_type: &'a str,
    /// Optional activity type within `trigger_type` (e.g. `opened`,
    /// `synchronize`, `reopened` for `pull_request`). `None` matches any
    /// accepted activity type of the trigger.
    pub event_action: Option<&'a str>,
    /// Branch the event targets, for the workflow formats that filter on it.
    ///
    /// A `branches:` filter under `on: pull_request` applies to the PR's **base**
    /// branch, not to `ref_name` (which is the head). Nothing carried that
    /// branch down here, so the matcher fell back to the repository's default
    /// branch — correct only for PRs that happen to target it, and silently
    /// wrong for a PR into `develop`. `None` keeps the old fallback and is the
    /// right answer for events that have no target branch (a push, a manual run).
    pub base_branch: Option<&'a str>,
    /// The branch a `pull_request` run's pull request comes from — what a job
    /// reads as `github.head_ref`. `None` for every other producer: on GitHub
    /// the name is empty outside a pull request, merge groups included.
    pub head_branch: Option<&'a str>,
    /// Where the ref stood before this event, for the `paths:` / `paths-ignore:`
    /// filters — they ask *which files changed*, and that is a diff, not a
    /// property of the new commit alone.
    ///
    /// `None` falls back to the commit's first parent for push-like events,
    /// which is exact for a merge commit or a single-commit push and an
    /// under-approximation for a fast-forward of several. The push transports
    /// know the real answer and pass it. A pull-request trigger instead derives
    /// its range from the merge base of `base_branch` and `commit_sha`; a
    /// merge-group trigger deliberately keeps the first-parent rule because
    /// its commit is already the speculative merge. The zero sha — the git
    /// protocol's "this ref did not exist" — is treated the same as `None`.
    pub previous_sha: Option<&'a str>,
    /// Named values supplied by a `workflow_dispatch` caller. Other producers
    /// pass `None`; an explicit empty map is equivalent to omitting `inputs`.
    pub inputs: Option<&'a HashMap<String, String>>,
    /// The workflow file and `- cron:` entry a [`SCHEDULE_EVENT`] run is for.
    /// `None` for every other producer. A schedule run without it selects no
    /// workflow at all — there is no "every scheduled workflow" event.
    pub schedule: Option<ScheduledRun<'a>>,
    /// Whether a person asked for a run of this very commit, as with a retry. Such a run
    /// takes its place in a `concurrency.group` whatever is there. One that follows an
    /// event leaves the pipeline of a newer commit alone: it has come late.
    pub by_hand: bool,
    pub triggered_by: Option<i64>,
    pub docker_enabled: bool,
    pub external_runners: bool,
    /// Whether jobs without an `image:` may run as a shell directly on the host.
    /// Defaults to `false` (secure): untrusted CI config must not execute on the
    /// server. When false, imageless jobs are refused unless dispatched to a
    /// Docker container or an external runner.
    pub allow_host_runner: bool,
    pub jwt_secret: Option<&'a str>,
    /// Secret the repository's CI secrets are encrypted with.
    ///
    /// Separate from [`jwt_secret`](Self::jwt_secret) since card_d740512de0a8:
    /// they used to be one value, so rotating the token-signing secret silently
    /// made every stored CI secret undecryptable and each job failed on its own
    /// with "failed to decrypt CI secret". `None` = no key, so no repository
    /// secrets are injected into the job environment.
    pub encryption_key: Option<&'a str>,
    pub external_url: Option<&'a str>,
}

/// What an agent run's pipeline is built from (ADR-0001 D1): the bot's
/// profile and the commit the run starts at, never a file in the repository.
pub struct AgentRunPipelineParams<'a> {
    pub db: &'a DatabaseConnection,
    pub repo_root: &'a Path,
    pub repo_id: i64,
    /// The default branch's head when the run was asked for.
    pub commit_sha: &'a str,
    /// `refs/heads/<default branch>`.
    pub ref_name: &'a str,
    /// The image the run's one job starts from.
    pub image: &'a str,
    /// The command it runs.
    pub command: &'a str,
    /// Runner labels the job needs; empty for any runner.
    pub runner_tags: &'a [String],
    /// The profile's run timeout, the job's timeout.
    pub timeout_secs: i64,
    /// The person who assigned the issue.
    pub triggered_by: Option<i64>,
    /// The attempt the pipeline carries. The engine points it at the pipeline
    /// in the transaction that writes the pipeline
    /// ([`rg_db::ops::agent_run_ops::link_attempt_pipeline`]), and refuses the
    /// whole pipeline with [`AttemptNotWaiting`] when another one already
    /// carries the attempt, or the attempt has ended — so an attempt is queued
    /// at most once, however many callers try, and never after a cancel.
    pub attempt_id: i64,
    pub docker_enabled: bool,
    pub external_runners: bool,
    pub allow_host_runner: bool,
    pub jwt_secret: Option<&'a str>,
    pub encryption_key: Option<&'a str>,
    pub external_url: Option<&'a str>,
}

/// Parameters for resuming an existing pipeline after a manual gate.
pub struct ResumePipelineParams<'a> {
    pub db: &'a DatabaseConnection,
    /// See [`TriggerPipelineParams::repo_root`].
    pub repo_root: &'a Path,
    pub repo_id: i64,
    pub pipeline_id: i64,
    pub docker_enabled: bool,
    pub external_runners: bool,
    /// See [`TriggerPipelineParams::allow_host_runner`].
    pub allow_host_runner: bool,
    pub jwt_secret: Option<&'a str>,
    /// See [`TriggerPipelineParams::encryption_key`].
    pub encryption_key: Option<&'a str>,
    pub external_url: Option<&'a str>,
}

/// The question [`CiTrigger::has_workflow_for_event`] answers.
///
/// A struct rather than five positional arguments because the gate and
/// [`TriggerPipelineParams`] have to agree on every one of them: the gate that
/// takes fewer inputs than the matcher it stands in front of is a gate that
/// answers a different question, which is how `previous_sha` would have gone
/// missing here while the trigger had it.
pub struct WorkflowEventQuery<'a> {
    pub repo_path: &'a Path,
    pub commit_sha: &'a str,
    pub event: &'a str,
    /// Optional activity type within `event` (e.g. `opened`, `synchronize`,
    /// `reopened`). `None` matches any accepted `types:` declaration.
    pub event_action: Option<&'a str>,
    pub ref_name: &'a str,
    /// See [`TriggerPipelineParams::base_branch`].
    pub base_branch: Option<&'a str>,
    /// See [`TriggerPipelineParams::previous_sha`].
    pub previous_sha: Option<&'a str>,
}

/// [`WorkflowEventQuery`] with its own copies of every field, so the
/// evaluation can move to a blocking thread (card_57ccfa9fdde3).
#[derive(Clone, Debug)]
pub struct OwnedWorkflowEventQuery {
    pub repo_path: std::path::PathBuf,
    pub commit_sha: String,
    pub event: String,
    pub event_action: Option<String>,
    pub ref_name: String,
    pub base_branch: Option<String>,
    pub previous_sha: Option<String>,
}

impl OwnedWorkflowEventQuery {
    pub fn new(query: WorkflowEventQuery<'_>) -> Self {
        Self {
            repo_path: query.repo_path.to_path_buf(),
            commit_sha: query.commit_sha.to_string(),
            event: query.event.to_string(),
            event_action: query.event_action.map(str::to_string),
            ref_name: query.ref_name.to_string(),
            base_branch: query.base_branch.map(str::to_string),
            previous_sha: query.previous_sha.map(str::to_string),
        }
    }

    pub fn as_query(&self) -> WorkflowEventQuery<'_> {
        WorkflowEventQuery {
            repo_path: &self.repo_path,
            commit_sha: &self.commit_sha,
            event: &self.event,
            event_action: self.event_action.as_deref(),
            ref_name: &self.ref_name,
            base_branch: self.base_branch.as_deref(),
            previous_sha: self.previous_sha.as_deref(),
        }
    }
}

/// The immutable repository revision whose manual-run form is being requested.
///
/// This lives next to [`WorkflowEventQuery`] because both are read-only probes
/// over the exact commit the subsequent trigger will use. Keeping the query on
/// [`CiTrigger`] preserves the `rg-http -> rg-core <- rg-ci` dependency seam.
pub struct WorkflowDispatchSchemaQuery<'a> {
    pub repo_path: &'a Path,
    pub commit_sha: &'a str,
}

/// The one manual-run contract formed by every dispatchable workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowDispatchSchema {
    /// Per-workflow declarations, retained for provenance in the web form.
    pub workflows: Vec<WorkflowDispatchWorkflow>,
    /// Deterministically name-sorted, compatible union used to render inputs.
    pub inputs: Vec<WorkflowDispatchInput>,
    /// Of the workflow files that name an event this server never emits, and of a
    /// native file that a manual run does not start.
    pub notes: Vec<WorkflowNote>,
}

/// Why a workflow file does not run for all it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowNote {
    /// Repository-relative, as [`WorkflowDispatchWorkflow::path`].
    pub path: String,
    pub reason: String,
}

/// One workflow that declares `on: workflow_dispatch` at a committed revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowDispatchWorkflow {
    /// Repository-relative workflow path, including its directory
    /// (`.gitea/workflows/` or `.github/workflows/`).
    pub path: String,
    /// Declared workflow name, or the filename stem when `name:` is absent.
    pub name: String,
    /// Deterministically name-sorted input declarations.
    pub inputs: Vec<WorkflowDispatchInput>,
}

/// Browser-facing shape of one validated `workflow_dispatch.inputs` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowDispatchInput {
    pub name: String,
    pub description: Option<String>,
    pub required: bool,
    /// Closed Actions vocabulary: boolean, choice, number, environment, string.
    pub input_type: String,
    /// Explicit declared default, rendered exactly as the string REST callers use.
    pub default: Option<String>,
    pub options: Vec<String>,
}

/// Who a pipeline is started for, and whom its webhooks name.
///
/// They differ for what a merge of the server's starts: the merge is whoever's had asked
/// for it, and the pipeline is started for whoever set the server going, if anybody did.
/// The jobs of a pipeline get their workload identity in the name of `triggered_by`, so
/// that is not changed for the sake of a webhook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartedBy {
    pub triggered_by: Option<i64>,
    pub sender_id: Option<i64>,
}

impl From<Option<i64>> for StartedBy {
    fn from(actor_id: Option<i64>) -> Self {
        Self {
            triggered_by: actor_id,
            sender_id: actor_id,
        }
    }
}

/// Identity of an automatic CI run whose repository-owned configuration was
/// rejected before the normal pipeline graph could be published.
pub struct ConfigurationFailureParams<'a> {
    pub db: &'a DatabaseConnection,
    pub write_pool: Option<&'a DatabaseConnection>,
    /// Where the CI-failure notification this row causes is announced in real
    /// time. `None` = no WebSocket hub in this process.
    pub notifier: Option<&'a std::sync::Arc<dyn crate::push_hooks::PushNotifier>>,
    pub repo_id: i64,
    pub commit_sha: &'a str,
    pub ref_name: &'a str,
    pub trigger_type: &'a str,
    pub by: StartedBy,
    /// The branch this run's `on:` filters would have been matched against —
    /// the same value the producer hands [`TriggerPipelineParams::base_branch`]
    /// on the path that succeeds. See [`publish_configuration_failure`] for why
    /// a diagnostic row has to carry it.
    pub base_branch: Option<&'a str>,
    /// The pull request's source branch, the same value the producer hands
    /// [`TriggerPipelineParams::head_branch`].
    pub head_branch: Option<&'a str>,
    /// Where the ref stood before the event that produced this run, the same
    /// value the producer hands [`TriggerPipelineParams::previous_sha`].
    pub previous_sha: Option<&'a str>,
    /// The cron entry a `schedule` run fired for, the same value the producer
    /// hands [`TriggerPipelineParams::schedule`]: without it the retry of this
    /// row selects no workflow at all.
    pub schedule: Option<ScheduledRun<'a>>,
}

/// Publish a terminal pipeline for a repository-owned CI configuration error.
///
/// Automatic push and pull-request producers run after the operation that made
/// the commit or PR visible. They therefore cannot return an `InvalidRequest`
/// to the original caller, but dropping it leaves no run on the pipelines page
/// and makes validly committed work look as if CI simply did not start.
///
/// Only the typed [`crate::error::InvalidRequest`] message is persisted. Bare
/// database, Git, and filesystem failures may contain operator paths or other
/// internal context and return `Ok(None)` so callers keep them in server logs.
/// The synthetic graph is committed atomically and already terminal, so no
/// runner can observe or claim its diagnostic job.
///
/// card_32422b3fdab1: the row records the event context its producer was
/// holding, not just the ref and the commit. `retry` accepts a pipeline
/// whatever its status, and "run the failed one again" is the most likely
/// retry of all — so this row is *more* likely to be replayed than a healthy
/// one, not less. Written without its `base_branch`, the retry of a pull
/// request into a non-default branch is judged against the default branch
/// instead: its `branches:` workflow then selects nothing and the run falls
/// through to `.plombir-git-ci.yml`, so a run that honestly failed on "CI
/// configuration rejected" can come back green on a different graph under the
/// same `201` (card_74d58ec3ac1e, for the read half).
///
/// `concurrency_group` and `dispatch_inputs` stay `NULL` on purpose and are not
/// on [`ConfigurationFailureParams`]: the group is resolved out of the very
/// workflow that was rejected, so no producer here has one, and this row is
/// already terminal and must not join a group it could cancel. No automatic
/// producer of a configuration failure carries dispatch inputs — a manual run
/// answers its caller directly instead of leaving a diagnostic row.
pub async fn publish_configuration_failure(
    params: ConfigurationFailureParams<'_>,
    error: &anyhow::Error,
) -> Result<Option<i64>> {
    let Some(log) = rejected_configuration_log(error) else {
        return Ok(None);
    };
    let text = FailedPipelineText {
        run_name: None,
        stage: "configuration",
        job: "CI configuration",
        log,
    };
    publish_failure(params, text, WrittenIf::Always)
        .await
        .map(Some)
}

fn rejected_configuration_log(error: &anyhow::Error) -> Option<String> {
    let reason = &error
        .downcast_ref::<crate::error::InvalidRequest>()?
        .message;
    Some(format!(
        "CI configuration rejected before any job could run.\n\n{reason}\n"
    ))
}

/// [`publish_configuration_failure`] for a push that was withheld: written once
/// for a commit of a branch, and refused with [`WithheldPushTaken`] after that.
pub async fn publish_withheld_push_failure(
    params: ConfigurationFailureParams<'_>,
    error: &anyhow::Error,
) -> Result<Option<i64>> {
    let Some(log) = rejected_configuration_log(error) else {
        return Ok(None);
    };
    let text = FailedPipelineText {
        run_name: None,
        stage: "configuration",
        job: "CI configuration",
        log,
    };
    publish_failure(params, text, WrittenIf::PushIsWithheld)
        .await
        .map(Some)
}

/// What has to be so for a failed pipeline to be written, asked in the transaction
/// that writes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WrittenIf {
    Always,
    /// Nobody has let this withheld push run ([`WithheldPushTaken`]).
    PushIsWithheld,
    /// The ref has no push pipeline at the commit ([`HasPushPipeline`]).
    NoPushPipeline,
}

/// The ref has got a push pipeline at its commit since it was looked for. Nothing was
/// written.
#[derive(Debug, thiserror::Error)]
#[error("{ref_name} has a push pipeline at {commit_sha} already")]
struct HasPushPipeline {
    ref_name: String,
    commit_sha: String,
}

/// The lock under which a branch left out of its push gets its failed pipeline, one
/// for a repository. It is taken as that of a concurrency group is.
const LEFT_OUT_LOCK: &str = "branches left out of a push";

/// What a pipeline that failed before it had a job says.
struct FailedPipelineText {
    run_name: Option<&'static str>,
    stage: &'static str,
    job: &'static str,
    log: String,
}

async fn publish_failure(
    params: ConfigurationFailureParams<'_>,
    text: FailedPipelineText,
    written_if: WrittenIf,
) -> Result<i64> {
    let db = crate::db::Db::new(
        params.db.clone(),
        params.write_pool.unwrap_or(params.db).clone(),
    )
    .with_notifier(params.notifier.cloned());
    let pipeline_id = write_failure(params, text, written_if).await?;
    crate::notification::thread::notify_ci_failed(&db, pipeline_id);
    Ok(pipeline_id)
}

/// [`publish_failure`] that nobody is told of.
async fn write_failure(
    params: ConfigurationFailureParams<'_>,
    text: FailedPipelineText,
    written_if: WrittenIf,
) -> Result<i64> {
    rg_db::contention::retry_transaction("publish a failed pipeline", || {
        write_failure_once(&params, &text, written_if)
    })
    .await
}

async fn write_failure_once(
    params: &ConfigurationFailureParams<'_>,
    text: &FailedPipelineText,
    written_if: WrittenIf,
) -> Result<i64> {
    let &ConfigurationFailureParams {
        db,
        write_pool,
        notifier: _,
        repo_id,
        commit_sha,
        ref_name,
        trigger_type,
        by,
        base_branch,
        head_branch,
        previous_sha,
        schedule,
    } = params;
    let now = chrono::Utc::now().naive_utc();
    let tx = write_pool
        .unwrap_or(db)
        .begin()
        .await
        .context("db: begin CI configuration failure transaction")?;
    let pipeline_id = match async {
        match written_if {
            WrittenIf::Always => {}
            WrittenIf::PushIsWithheld => {
                WithheldPushTaken::unless_claimed(&tx, repo_id, ref_name, commit_sha).await?;
            }
            WrittenIf::NoPushPipeline => {
                use rg_db::ops::pipeline_ops;
                pipeline_ops::acquire_pipeline_concurrency_lock(&tx, repo_id, LEFT_OUT_LOCK)
                    .await?;
                if pipeline_ops::push_pipeline_exists(&tx, repo_id, ref_name, commit_sha).await? {
                    return Err(anyhow::Error::new(HasPushPipeline {
                        ref_name: ref_name.to_string(),
                        commit_sha: commit_sha.to_string(),
                    }));
                }
            }
        }
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline_row_sent_by(
            &tx,
            rg_db::ops::pipeline_ops::NewPipeline {
                repo_id,
                commit_sha,
                ref_name,
                trigger_type,
                triggered_by: by.triggered_by,
                concurrency_group: None,
                dispatch_inputs: None,
                base_branch,
                head_branch,
                previous_sha,
                schedule: schedule.map(|run| (run.workflow, run.cron)),
                run_name: text.run_name,
            },
            by.sender_id,
        )
        .await?;
        let stage = rg_db::ops::pipeline_ops::create_stage(&tx, pipeline.id, text.stage, 0).await?;
        let job = rg_db::ops::pipeline_ops::create_job(
            &tx, stage.id, text.job, "", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await?;
        rg_db::ops::pipeline_ops::update_job_result(
            &tx,
            job.id,
            "failed",
            Some(1),
            Some(&text.log),
            Some(now),
            Some(now),
        )
        .await?;
        rg_db::ops::pipeline_ops::update_stage_status(
            &tx,
            stage.id,
            "failed",
            Some(now),
            Some(now),
        )
        .await?;
        rg_db::ops::pipeline_ops::update_pipeline_status(
            &tx,
            pipeline.id,
            "failed",
            Some(now),
            Some(now),
        )
        .await?;
        if written_if == WrittenIf::PushIsWithheld {
            rg_db::ops::withheld_push_ops::record_pipeline(
                &tx,
                repo_id,
                ref_name,
                commit_sha,
                pipeline.id,
            )
            .await?;
        }
        Ok::<i64, anyhow::Error>(pipeline.id)
    }
    .await
    {
        Ok(pipeline_id) => pipeline_id,
        Err(error) => {
            if let Err(rollback_error) = tx.rollback().await {
                tracing::error!(
                    repo_id,
                    commit_sha,
                    error = %format!("{rollback_error:#}"),
                    "CI configuration failure graph could not be rolled back"
                );
            }
            return Err(error.context("db: publish CI configuration failure graph"));
        }
    };
    tx.commit()
        .await
        .context("db: commit CI configuration failure graph")?;
    Ok(pipeline_id)
}

/// Trait for CI pipeline triggering, implemented by `rg-ci`.
///
/// M-14: This trait decouples `rg-http` from `rg-ci`. The HTTP layer
/// calls through this trait instead of directly importing `rg-ci`.
pub trait CiTrigger: Send + Sync {
    /// Check if a repo has CI config at the given commit.
    fn has_ci_config(&self, repo_path: &Path, commit_sha: &str) -> bool;

    /// Fallible form of [`Self::has_ci_config`].
    ///
    /// The bool form is fail-open by construction: a repository that cannot be
    /// opened answers `false`, i.e. "no CI here". That is the right answer for
    /// the callers whose `false` merely declines to *create* something — the
    /// post-push hook, the manual trigger — and the wrong one for a caller
    /// whose `false` is a **permissive** verdict. The merge queue is that
    /// caller: `false` there means `MergeGroupState::Ready`, and the pull
    /// request is merged because the server could not look at the repository
    /// (card_64dd8532326d).
    ///
    /// Test doubles and engines whose config probe cannot fail inherit the
    /// bool contract, exactly as they do for
    /// [`Self::has_workflow_for_event_checked`].
    fn has_ci_config_checked(&self, repo_path: &Path, commit_sha: &str) -> Result<bool> {
        Ok(self.has_ci_config(repo_path, commit_sha))
    }

    /// Async callers use this form so the production Git read can run on a
    /// blocking thread. Cheap test doubles inherit the checked verdict.
    fn has_ci_config_checked_async<'a>(
        &'a self,
        repo_path: &'a Path,
        commit_sha: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        let answer = self.has_ci_config_checked(repo_path, commit_sha);
        Box::pin(async move { answer })
    }

    /// Whether a workflow or the native file at `commit_sha` is actually triggered
    /// by `event`.
    ///
    /// [`has_ci_config`](Self::has_ci_config) answers the weaker question
    /// "is there a pipeline definition here at all", which for `pull_request`
    /// is a false yes on every repository whose native config does not name it in
    /// `on:`: that one describes a push pipeline, which would be run a second time,
    /// identically, on every PR open and every PR sync.
    ///
    /// `base_branch` is the PR's target branch (see
    /// [`TriggerPipelineParams::base_branch`]); `None` for events without one.
    /// `previous_sha` is the same value the trigger takes (see
    /// [`TriggerPipelineParams::previous_sha`]) and for the same reason: this
    /// gate has to answer with the *same* filters the trigger will apply, or it
    /// refuses a workflow the trigger would have run — or the other way round.
    fn has_workflow_for_event(&self, query: WorkflowEventQuery<'_>) -> bool;

    /// Fallible form of [`Self::has_workflow_for_event`].
    ///
    /// Test doubles and engines whose event probe cannot fail inherit the bool
    /// contract. The production engine overrides this so an unreadable or
    /// invalid workflow does not collapse into the same `false` as a valid
    /// workflow that simply does not select this event.
    fn has_workflow_for_event_checked(&self, query: WorkflowEventQuery<'_>) -> Result<bool> {
        Ok(self.has_workflow_for_event(query))
    }

    /// [`Self::has_workflow_for_event_checked`] for an async caller.
    ///
    /// The answer reads every workflow blob at the commit, parses them and
    /// diffs the event's trees for `paths:` filters — work whose size the
    /// repository picks, which must not run on an async worker
    /// (card_57ccfa9fdde3). The production engine moves it to a blocking
    /// thread; a test double whose probe is free inherits this synchronous
    /// default.
    fn has_workflow_for_event_async<'a>(
        &'a self,
        query: WorkflowEventQuery<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>> {
        let answer = self.has_workflow_for_event_checked(query);
        Box::pin(async move { answer })
    }

    /// Whether [`Self::trigger_pipeline`] for this event would leave a pipeline, be
    /// it only the failed one that names what is wrong with the configuration.
    ///
    /// For a push that starts no more of them, which is to say how many it left out.
    /// A test double whose configuration selects every push inherits this default.
    fn would_start_pipeline_async<'a>(
        &'a self,
        query: WorkflowEventQuery<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        self.has_ci_config_checked_async(query.repo_path, query.commit_sha)
    }

    /// Why nothing at the commit runs for `event`, when no CI file there names it;
    /// `None` when one does, and when that cannot be told.
    fn unnamed_event_async<'a>(
        &'a self,
        _repo_path: &'a Path,
        _commit_sha: &'a str,
        _event: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    /// Return the validated manual-run form at an immutable commit.
    ///
    /// The default fails loudly instead of claiming there are no inputs. That
    /// makes a newly-added engine implementation visibly incomplete rather than
    /// recreating the web dead-wiring this method exists to close.
    fn workflow_dispatch_schema(
        &self,
        _query: WorkflowDispatchSchemaQuery<'_>,
    ) -> Result<WorkflowDispatchSchema> {
        anyhow::bail!("this CI engine does not expose workflow_dispatch input schemas")
    }

    /// The `on: schedule` entries the workflows at an immutable commit declare,
    /// one item per workflow file that has any, sorted by file name.
    ///
    /// Fails loudly by default for the reason
    /// [`Self::workflow_dispatch_schema`] does: an engine that inherited an
    /// empty answer would have a scheduler that never fires and says nothing.
    fn scheduled_workflows(
        &self,
        _repo_path: &Path,
        _commit_sha: &str,
    ) -> Result<Vec<WorkflowSchedule>> {
        anyhow::bail!("this CI engine does not expose `on: schedule` declarations")
    }

    /// Replace the placeholder of a matrix that reads a needed job's outputs
    /// with its variants, once the stage it is in may run.
    ///
    /// `Some(pipeline)` when what the needed job left made no matrix, the
    /// placeholder failed, and that finished the pipeline: the caller owes it
    /// the completion hooks a finished job would have fired.
    ///
    /// Fails loudly by default: an engine that inherited a silent no-op would
    /// leave the placeholder `pending` for good, its pipeline running with no
    /// job anyone can take.
    #[allow(clippy::type_complexity)]
    fn expand_deferred_matrix<'a>(
        &'a self,
        _db: &'a DatabaseConnection,
        _placeholder: &'a rg_db::entities::pipeline_job::Model,
    ) -> Pin<Box<dyn Future<Output = Result<Option<rg_db::entities::pipeline::Model>>> + Send + 'a>>
    {
        Box::pin(async {
            anyhow::bail!("this CI engine cannot expand a matrix decided at run time")
        })
    }

    /// Decide a job held until the jobs it needs have finished, once the stage
    /// it is in may run: release it to run, or skip it because its `if:` is
    /// false or a job it needs was skipped.
    ///
    /// Answers the pipelines that ended by it: the job's own when that verdict
    /// finished it, and those of the others in the concurrency group the job
    /// joined. The caller owes each what follows its end. `repo_path` is the
    /// repository on disk.
    ///
    /// Fails loudly by default, for the reason
    /// [`Self::expand_deferred_matrix`] does: a silent no-op would leave the
    /// job held for good.
    #[allow(clippy::type_complexity)]
    fn decide_deferred_condition<'a>(
        &'a self,
        _db: &'a DatabaseConnection,
        _repo_path: &'a Path,
        _job: &'a rg_db::entities::pipeline_job::Model,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<rg_db::ops::pipeline_concurrency_ops::EndedPipeline>>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            anyhow::bail!("this CI engine cannot decide a job that waits for the jobs it needs")
        })
    }

    /// Trigger a CI pipeline. Returns the pipeline ID.
    fn trigger_pipeline<'a>(
        &'a self,
        params: TriggerPipelineParams<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<i64>> + Send + 'a>>;

    /// [`Self::trigger_pipeline`] for an event that is not of `triggered_by`'s making:
    /// its webhooks name `sender_id`, see [`StartedBy`]. A test double that keeps no
    /// pipelines inherits one that forgets it.
    fn trigger_pipeline_sent_by<'a>(
        &'a self,
        params: TriggerPipelineParams<'a>,
        _sender_id: Option<i64>,
    ) -> Pin<Box<dyn Future<Output = Result<i64>> + Send + 'a>> {
        self.trigger_pipeline(params)
    }

    /// [`Self::trigger_pipeline`] for a push that was withheld until a person
    /// approved its commit: at most one pipeline for a commit of a branch,
    /// whoever asks and however many at once. The claim of the push
    /// ([`WithheldPushTaken::unless_claimed`]) and the pipeline are one
    /// transaction; when the push is taken, nothing is written and the answer is
    /// that error.
    ///
    /// Fails loudly by default: an engine that inherited [`Self::trigger_pipeline`]
    /// here would start the push once more with every approval.
    fn trigger_withheld_push<'a>(
        &'a self,
        _params: TriggerPipelineParams<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<i64>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("this CI engine cannot start a withheld push") })
    }

    /// Resume an existing pipeline whose manual job has been released, or whose
    /// runner is gone. Of a pipeline that has finished, the embedded runner only
    /// removes what is left: its containers and its workspace.
    fn resume_pipeline<'a>(
        &'a self,
        params: ResumePipelineParams<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    /// Queue an agent run as a pipeline of one job (ADR-0001 D1): `pipeline →
    /// stage → job` written from `params`, under [`AGENT_RUN_EVENT`], without
    /// reading any CI configuration. Returns the pipeline id.
    ///
    /// Fails loudly by default, for the reason
    /// [`Self::expand_deferred_matrix`] does: an engine that inherited a quiet
    /// answer would report a run as started that no runner will ever see.
    fn enqueue_agent_run<'a>(
        &'a self,
        _params: AgentRunPipelineParams<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<i64>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("this CI engine cannot run an agent") })
    }
}

/// Operator-facing wording for "this commit carries no pipeline definition".
///
/// It lives next to [`has_ci_config`] so the message cannot drift from what the
/// gate actually accepts: the manual-trigger endpoint used to answer
/// `no .plombir-git-ci.yml found`, while `.gitea/workflows/` has been recognised
/// for just as long — so a repository using Gitea Actions was told its perfectly
/// valid config did not exist.
pub const NO_CI_CONFIG_MESSAGE: &str =
    "no CI config found at this commit — expected `.plombir-git-ci.yml`, `.forgejo/workflows/*.yml`, `.gitea/workflows/*.yml` or `.github/workflows/*.yml`";

/// Check if a repo has any CI config at the given commit.
///
/// M-14: Moved from `rg-ci` to `rg-core` so it can be used without
/// depending on `rg-ci`.
///
/// **Fail-open on purpose:** a repository that cannot even be opened answers
/// `false`, i.e. "no CI here", so a broken repository never blocks a push. What
/// it must not do is stay *silent* about it — see [`has_ci_config_checked`] for
/// why, and for the variant that reports instead of swallowing.
pub fn has_ci_config(repo_path: &Path, commit_sha: &str) -> bool {
    match has_ci_config_checked(repo_path, commit_sha) {
        Ok(present) => present,
        Err(error) => {
            // `{:#}` keeps the whole anyhow chain: the context names the path,
            // the cause carries the actual reason gix refused to open it.
            tracing::warn!(
                repo = %repo_path.display(),
                "CI gate: cannot open repository, treating the commit as having no CI config: {:#}",
                error
            );
            false
        }
    }
}

/// [`has_ci_config`] without the fail-open: `Err` means the repository itself
/// could not be opened, so the answer is "unknown", not "no CI config".
///
/// The gate runs ahead of `trigger_pipeline` in all four trigger paths (the
/// post-push hook, the manual trigger, the merge queue and review-suggestions),
/// and every one of them simply returns when it answers `false`. With the open
/// error dropped on the floor, a repository whose `objects/` became unreadable,
/// whose `HEAD` got corrupted, or which was removed from under the server
/// accepted pushes while quietly creating no pipeline and logging nothing at
/// all — "this repo has no CI config" and "the server cannot read this repo"
/// were indistinguishable. `trigger_pipeline` itself would have said
/// `failed to open repository: {path}`, but the gate never let it run.
pub fn has_ci_config_checked(repo_path: &Path, commit_sha: &str) -> Result<bool> {
    use anyhow::Context;

    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {}", repo_path.display()))?;

    // An unborn HEAD is the one ordinary negative commit case: a freshly
    // initialized repository has no tree in which a CI config could exist.
    // Every other failure below is storage or object corruption and must remain
    // observable to the fail-open wrapper.
    if commit_sha == "HEAD" && repo.head()?.is_unborn() {
        return Ok(false);
    }

    let commit = repo
        .rev_parse_single(commit_sha)
        .with_context(|| format!("failed to resolve CI commit {commit_sha}"))?
        .object()
        .with_context(|| format!("failed to read CI commit {commit_sha}"))?
        .peel_to_tree()
        .with_context(|| format!("failed to read CI tree at commit {commit_sha}"))?;

    // Every source the engine reads, from the engine's own lists: a gate that
    // knew only `.gitea/workflows` kept every repository brought over from
    // GitHub from reaching it — no pipeline and no refusal either — and a copy
    // of the list here would do the same to the next directory the engine
    // learns (card_ee0b5e755a56).
    for path in WORKFLOW_DIRS.iter().chain(NATIVE_CI_FILES.iter()) {
        if commit
            .lookup_entry_by_path(path)
            .with_context(|| format!("failed to look up {path} at commit {commit_sha}"))?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod configuration_failure_tests {
    use super::{publish_configuration_failure, ConfigurationFailureParams, NoMatchingCiJobs};
    use crate::test_support::migrated_memory_database;
    use sea_orm::{DatabaseConnection, NotSet, Set};

    async fn repository(db: &DatabaseConnection) -> rg_db::entities::repository::Model {
        let user = rg_db::ops::user_ops::create_user(
            db,
            "config-failure-owner",
            "config-failure@example.invalid",
            "",
            "Config Failure",
        )
        .await
        .expect("create repository owner");
        let now = chrono::Utc::now();
        rg_db::ops::repo_ops::create(
            db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("config-failure".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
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
        .expect("create repository")
    }

    /// Another writer that is ahead costs the failed pipeline nothing but time, and
    /// it is written where all writes go, not on the connections of the readers.
    #[tokio::test]
    async fn a_failed_pipeline_waits_out_another_writer_on_the_write_pool() {
        use sea_orm::{ConnectionTrait as _, TransactionTrait as _};

        let temp = tempfile::tempdir().unwrap();
        let db = crate::test_support::migrated_file_database(temp.path()).await;
        let repo = repository(&db).await;
        let url = format!("sqlite://{}", temp.path().join("test.db").display());
        let open = || rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1);
        let write_pool = open().await.unwrap();
        // Refused at once, and not after the seconds a statement may wait.
        write_pool
            .execute_unprepared("PRAGMA busy_timeout = 0")
            .await
            .unwrap();
        let readers = open().await.unwrap();
        readers
            .execute_unprepared("PRAGMA query_only = ON")
            .await
            .unwrap();

        let ahead = db.begin().await.unwrap();
        ahead
            .execute_unprepared("UPDATE repositories SET stars_count = stars_count")
            .await
            .unwrap();
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            ahead.commit().await.unwrap();
        };
        let refusal = crate::error::invalid_request("unsupported key");
        let params = ConfigurationFailureParams {
            db: &readers,
            write_pool: Some(&write_pool),
            notifier: None,
            repo_id: repo.id,
            commit_sha: "0123456789012345678901234567890123456789",
            ref_name: "refs/heads/main",
            trigger_type: "push",
            by: Some(repo.owner_id).into(),
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
        };
        let (written, ()) = tokio::join!(publish_configuration_failure(params, &refusal), release);
        let pipeline_id = written.unwrap().expect("a typed refusal is published");
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, pipeline_id)
            .await
            .unwrap()
            .expect("it is written");
        assert_eq!(pipeline.status, "failed");
    }

    #[tokio::test]
    async fn only_a_typed_configuration_refusal_becomes_a_terminal_visible_graph() {
        let db = migrated_memory_database().await;
        let repo = repository(&db).await;
        let params = || ConfigurationFailureParams {
            db: &db,
            write_pool: None,
            notifier: None,
            repo_id: repo.id,
            commit_sha: "0123456789012345678901234567890123456789",
            ref_name: "refs/pull/7/head",
            trigger_type: crate::pull_request::ci::PULL_REQUEST_EVENT,
            by: Some(repo.owner_id).into(),
            base_branch: Some("develop"),
            head_branch: None,
            previous_sha: None,
            schedule: None,
        };
        let refusal =
            crate::error::invalid_request("unsupported key `types` in .gitea/workflows/pr.yml");

        let pipeline_id = publish_configuration_failure(params(), &refusal)
            .await
            .expect("publish the diagnostic graph")
            .expect("a typed refusal must be published");
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, pipeline_id)
            .await
            .expect("read pipeline")
            .expect("pipeline exists");
        let stages = rg_db::ops::pipeline_ops::list_stages_by_pipeline(&db, pipeline_id)
            .await
            .expect("read stages");
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipeline_id)
            .await
            .expect("read jobs");

        assert_eq!(pipeline.status, "failed");
        assert_eq!(
            pipeline.trigger_type,
            crate::pull_request::ci::PULL_REQUEST_EVENT
        );
        assert!(pipeline.started_at.is_some() && pipeline.finished_at.is_some());
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].name, "configuration");
        assert_eq!(stages[0].status, "failed");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "CI configuration");
        assert_eq!(jobs[0].status, "failed");
        assert_eq!(jobs[0].exit_code, Some(1));
        let log = jobs[0].log.as_deref().expect("diagnostic log");
        assert!(log.contains(".gitea/workflows/pr.yml"), "{log}");
        assert!(log.contains("types"), "{log}");

        // card_32422b3fdab1: the diagnostic row is written through the same
        // provenance-carrying constructor as a healthy one, because `retry`
        // takes it like any other row. What the producer did not hand over
        // stays `NULL` — including the concurrency group, which is resolved out
        // of the very workflow that was rejected and which this already
        // terminal row must never join.
        assert_eq!(pipeline.base_branch.as_deref(), Some("develop"));
        assert_eq!(pipeline.previous_sha, None);
        assert_eq!(pipeline.concurrency_group, None);
        assert_eq!(pipeline.dispatch_inputs, None);

        let infrastructure =
            anyhow::anyhow!("db: repository lookup failed at /srv/private/plombir-git.sqlite");
        assert_eq!(
            publish_configuration_failure(params(), &infrastructure)
                .await
                .expect("classification itself must not fail"),
            None,
            "operator-only infrastructure context must never become a repository-visible job log"
        );
        let (_, total) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo.id, 0, 10)
                .await
                .expect("list repository pipelines");
        assert_eq!(total, 1, "the infrastructure failure created a second row");

        let no_match = anyhow::Error::new(NoMatchingCiJobs::new("refs/heads/feature"));
        assert_eq!(
            publish_configuration_failure(params(), &no_match)
                .await
                .expect("classification itself must not fail"),
            None,
            "a valid `only:` selection outcome must not become a failed configuration graph"
        );
        let (_, total) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo.id, 0, 10)
                .await
                .expect("list repository pipelines");
        assert_eq!(total, 1, "the no-match outcome created a second row");
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::{
        ci_job_token_ttl_secs, dispatched_job_timeout_secs, resolve_job_timeout_secs,
        DEFAULT_JOB_TIMEOUT_SECS, JOB_TIMEOUT_MAX_SECS, JOB_TIMEOUT_MIN_SECS,
    };

    #[test]
    fn a_declared_timeout_inside_the_range_is_used_verbatim() {
        for declared in [JOB_TIMEOUT_MIN_SECS, 900, JOB_TIMEOUT_MAX_SECS] {
            assert_eq!(
                resolve_job_timeout_secs(1, Some(declared), DEFAULT_JOB_TIMEOUT_SECS),
                declared as u64
            );
        }
    }

    /// No declared timeout is the ordinary "use the instance default" case,
    /// including the documented `0` = unbounded.
    #[test]
    fn an_absent_timeout_takes_the_server_default() {
        assert_eq!(
            resolve_job_timeout_secs(1, None, DEFAULT_JOB_TIMEOUT_SECS),
            DEFAULT_JOB_TIMEOUT_SECS
        );
        assert_eq!(resolve_job_timeout_secs(1, None, 0), 0);
        assert_eq!(
            resolve_job_timeout_secs(1, None, u64::MAX),
            JOB_TIMEOUT_MAX_SECS as u64
        );
    }

    /// A persisted value the validator would have refused cannot be honoured,
    /// so it falls back — but to one number shared by every consumer, not to
    /// whatever each call site happened to clamp or `unwrap_or` its way to.
    #[test]
    fn an_out_of_range_persisted_timeout_falls_back_to_one_shared_answer() {
        for declared in [-1, 0, JOB_TIMEOUT_MAX_SECS + 1, i64::MIN] {
            assert_eq!(
                resolve_job_timeout_secs(1, Some(declared), DEFAULT_JOB_TIMEOUT_SECS),
                DEFAULT_JOB_TIMEOUT_SECS
            );
        }
    }

    /// The token has to outlive the run it was issued for. An unbounded job
    /// used to mint a six-minute token, because `0` went through a
    /// `clamp(60, …)` that read it as one minute rather than as "no limit".
    #[test]
    fn the_job_token_outlives_the_run_it_was_issued_for() {
        assert!(ci_job_token_ttl_secs(900) > 900);
        assert!(
            ci_job_token_ttl_secs(1) >= 360,
            "a one-second job still has to fetch sources and report back"
        );
        assert_eq!(
            ci_job_token_ttl_secs(0),
            ci_job_token_ttl_secs(JOB_TIMEOUT_MAX_SECS as u64),
            "unbounded is the ceiling, not the floor"
        );
        assert!(ci_job_token_ttl_secs(u64::MAX) > JOB_TIMEOUT_MAX_SECS);
    }

    /// The regression this seam exists for: `timeouts.job_secs = 0` means "no
    /// timeout", and dispatching it as `1` killed every externally-run job a
    /// second after it started.
    #[test]
    fn an_unbounded_job_is_dispatched_as_the_ceiling_not_as_one_second() {
        assert_eq!(dispatched_job_timeout_secs(0), JOB_TIMEOUT_MAX_SECS);
        assert_eq!(dispatched_job_timeout_secs(900), 900);
        assert_eq!(dispatched_job_timeout_secs(1), JOB_TIMEOUT_MIN_SECS);
        assert_eq!(
            dispatched_job_timeout_secs(u64::MAX),
            JOB_TIMEOUT_MAX_SECS,
            "the wire field never carries a value the agent would refuse"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        has_ci_config, has_ci_config_checked, NATIVE_CI_FILES, NO_CI_CONFIG_MESSAGE, WORKFLOW_DIRS,
    };

    /// The bug: an unopenable repository was indistinguishable from one that
    /// simply has no pipeline definition, and nothing was logged either way.
    /// The checked variant is what makes the difference observable — and
    /// testable without capturing a tracing subscriber.
    #[test]
    fn a_repository_that_cannot_be_opened_is_an_error_not_a_plain_no() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nothing-here.git");

        let error = has_ci_config_checked(&missing, "deadbeef")
            .expect_err("a path that is not a repository must not answer a confident `false`");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(missing.to_str().unwrap()),
            "error must name the repository path: {rendered}"
        );
        assert!(
            rendered.contains("failed to open repository"),
            "error must say the open failed: {rendered}"
        );
    }

    /// The gate itself stays fail-open: a broken repository must never block a
    /// push, it must only stop being silent about it.
    #[test]
    fn the_gate_stays_fail_open_on_an_unopenable_repository() {
        let dir = tempfile::tempdir().unwrap();

        assert!(!has_ci_config(
            &dir.path().join("nothing-here.git"),
            "deadbeef"
        ));
    }

    /// A real repository with no CI config is the ordinary negative answer, and
    /// it must stay distinct from the error above.
    #[test]
    fn a_repository_without_ci_config_answers_a_clean_no() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("empty.git");
        gix::init_bare(&repo_path).expect("a bare repo must initialise");

        assert!(
            !has_ci_config_checked(&repo_path, "HEAD").expect("an openable repo must not error"),
            "a repository with no CI config must answer `false`, not error"
        );
        assert!(!has_ci_config(&repo_path, "HEAD"));
    }

    /// The card's deploy-shaped scenario: the reference remains readable but
    /// its commit object disappears from the store. The gate must preserve the
    /// error for the fail-open wrapper instead of returning a confident no.
    #[test]
    fn a_missing_commit_object_does_not_pass_for_a_missing_ci_config() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("work");
        let git = rg_git::cli_gateway::GitCommandGateway::new().expect("git must be installed");
        git.run_or_bail(&["init", "-q", repo_path.to_str().unwrap()], None)
            .unwrap();
        std::fs::write(repo_path.join(".plombir-git-ci.yml"), "jobs: {}\n").unwrap();
        for args in [
            vec!["config", "user.email", "ci@example.com"],
            vec!["config", "user.name", "CI"],
            vec!["add", "."],
            vec!["-c", "commit.gpgsign=false", "commit", "-qm", "ci"],
        ] {
            git.run_or_bail(&args, Some(&repo_path)).unwrap();
        }
        let sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();

        // Sanity: with the objects readable the gate finds the config.
        assert!(
            has_ci_config(&repo_path, &sha),
            "the fixture itself must have a discoverable CI config"
        );

        let object_path = repo_path
            .join(".git")
            .join("objects")
            .join(&sha[..2])
            .join(&sha[2..]);
        assert!(
            object_path.exists(),
            "fixture must keep HEAD as a loose object"
        );
        std::fs::remove_file(&object_path).unwrap();

        // Fail-open is preserved (a push is never blocked)...
        let gate = has_ci_config(&repo_path, &sha);
        // ...but the reason is now retrievable rather than dropped on the floor.
        let checked = has_ci_config_checked(&repo_path, &sha)
            .expect_err("a missing commit object must not become no CI config");

        assert!(!gate, "the gate must stay fail-open, not block the push");
        let rendered = format!("{checked:#}");
        assert!(
            rendered.contains("failed to resolve CI commit"),
            "error must preserve the failed object-store lookup: {rendered}"
        );
    }

    /// The manual trigger used to name only `.plombir-git-ci.yml`, so a repository
    /// driving CI from `.gitea/workflows/` was told its config did not exist.
    #[test]
    fn the_operator_message_names_every_accepted_location() {
        for source in WORKFLOW_DIRS.iter().chain(NATIVE_CI_FILES.iter()) {
            assert!(
                NO_CI_CONFIG_MESSAGE.contains(source),
                "the message does not name {source}, a source the engine reads"
            );
        }
    }

    /// A repository brought over from GitHub keeps its workflows in
    /// `.github/workflows`, and the engine reads them there. The gate in front
    /// of it knew only `.gitea/workflows`, so every trigger path returned
    /// before the engine was asked: no pipeline, and no refusal saying why.
    ///
    /// The same held for a repository brought over from Forgejo, whose
    /// workflows live in `.forgejo/workflows` (card_ee0b5e755a56): every
    /// directory the engine reads has to pass the gate on its own.
    #[test]
    fn a_commit_with_only_one_workflow_directory_has_a_ci_config() {
        for workflow_dir in WORKFLOW_DIRS {
            let dir = tempfile::tempdir().unwrap();
            let repo_path = dir.path().join("work");
            let git = rg_git::cli_gateway::GitCommandGateway::new().expect("git must be installed");
            git.run_or_bail(&["init", "-q", repo_path.to_str().unwrap()], None)
                .unwrap();
            std::fs::create_dir_all(repo_path.join(workflow_dir)).unwrap();
            std::fs::write(
                repo_path.join(workflow_dir).join("ci.yml"),
                "on: push\njobs:\n  test:\n    steps:\n      - run: echo ok\n",
            )
            .unwrap();
            for args in [
                vec!["config", "user.email", "ci@example.com"],
                vec!["config", "user.name", "CI"],
                vec!["add", "."],
                vec!["-c", "commit.gpgsign=false", "commit", "-qm", "ci"],
            ] {
                git.run_or_bail(&args, Some(&repo_path)).unwrap();
            }

            assert!(
                has_ci_config_checked(&repo_path, "HEAD").expect("an openable repo must not error"),
                "`{workflow_dir}` must let the commit reach the workflow engine"
            );
        }
    }
}
