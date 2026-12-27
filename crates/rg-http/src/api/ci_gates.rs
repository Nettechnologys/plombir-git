//! Whether somebody may let a job that waits for a person go on.
//!
//! A `when: manual` job waits for Play, one bound for a protected environment
//! for an approval. Both of those requests ask [`Gates`] first, and so does the
//! answer that tells a reader whether they may send one. The last word on
//! whether the pipeline still stands at the job's stage, and whether its merge
//! group can still pass, belongs to the transaction that releases it, which asks
//! the same [`waits_at_stage`](rg_db::ops::pipeline_ops::waits_at_stage) and
//! [`merge_group_is_over`](rg_db::ops::pipeline_ops::merge_group_is_over) under
//! the pipeline's lock.

use std::collections::HashMap;

use rg_db::entities::{ci_environment, pipeline, pipeline_stage, repository};
use rg_db::ops::pipeline_ops::{is_active_pipeline_work, waits_at_stage};
use serde::Serialize;
use utoipa::ToSchema;

use crate::agent_scope::TokenGrant;
use crate::api::repo_access;
use crate::error::AppError;
use crate::AppState;

/// What a job that waits for a person waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateAction {
    Play,
    Approve,
}

impl GateAction {
    /// The status of a job, and of the pipeline that stands at it.
    fn status(self) -> &'static str {
        match self {
            Self::Play => "manual",
            Self::Approve => "waiting_approval",
        }
    }
}

/// Why the job is not let go on. It speaks of the job and of the one who asks,
/// never of who else might be asked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    /// Nobody is signed in.
    SignIn,
    /// Only somebody who may write to the repository plays its jobs.
    NoWriteAccess,
    /// A bot does not approve a deployment.
    NeedsPerson,
    /// Neither an administrator nor on the environment's list.
    NotAnApprover,
    /// The job does not wait for this action.
    NotWaiting(GateAction),
    /// The pipeline has yet to come to the job's stage, or has left it.
    NotReached,
    /// The pipeline checks a merge group that has failed or left the queue.
    GroupOver,
    /// The job waits for an approval and names no environment.
    NoEnvironment,
    /// The environment was deleted, or is not protected any more.
    EnvironmentGone,
    /// The code comes from outside and nobody approved its CI.
    HeldCode,
    /// They did, and more approvals are needed.
    AlreadyApproved,
}

impl Refusal {
    /// The name a client tells the refusals apart by.
    fn reason(self) -> &'static str {
        match self {
            Self::SignIn => "sign_in",
            Self::NoWriteAccess => "no_write_access",
            Self::NeedsPerson => "needs_person",
            Self::NotAnApprover => "not_an_approver",
            Self::NotWaiting(_) => "not_waiting",
            Self::NotReached => "not_reached",
            Self::GroupOver => "group_over",
            Self::NoEnvironment | Self::EnvironmentGone => "no_environment",
            Self::HeldCode => "held_code",
            Self::AlreadyApproved => "already_approved",
        }
    }
}

/// The person a job waits for, as far as the one who reads it is concerned.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct JobGateResponse {
    /// `play` for a `when: manual` job, `approve` for one bound for a protected
    /// environment: the request that lets the job go on.
    #[schema(value_type = String)]
    action: GateAction,
    /// Whether that request would be granted to the caller now.
    allowed: bool,
    /// Why not: `not_reached` (the pipeline does not wait at this job yet),
    /// `group_over` (it checks a merge group that has failed or left the merge
    /// queue), `sign_in`, `no_write_access`, `not_an_approver`, `needs_person` (the
    /// caller is a bot), `already_approved` (by the caller, and more approvals
    /// are needed), `held_code` (nobody approved CI of code from outside) or
    /// `no_environment` (it is gone or no longer protected). Absent when the
    /// request would be granted.
    reason: Option<&'static str>,
}

impl From<Refusal> for AppError {
    // The state refusals are 409 rather than 400 or 404: the request is well
    // formed and authorized, and what the client can do is read the state again.
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::SignIn => Self::unauthorized("authentication required"),
            Refusal::NoWriteAccess => Self::forbidden("write access denied"),
            Refusal::NeedsPerson => Self::forbidden(NEEDS_PERSON),
            Refusal::NotAnApprover => {
                Self::forbidden("user is not an allowed environment approver")
            }
            Refusal::NotWaiting(GateAction::Play) => {
                Self::conflict("job is not awaiting manual action")
            }
            Refusal::NotWaiting(GateAction::Approve) => {
                Self::conflict("job is not awaiting environment approval")
            }
            Refusal::NotReached => Self::conflict(
                "the pipeline does not wait at this job's stage: what comes before it has not \
                 finished",
            ),
            Refusal::GroupOver => Self::conflict(
                "nothing can come of this merge group any more: a job of it has failed, or the \
                 merge queue no longer waits for this pipeline",
            ),
            Refusal::NoEnvironment => Self::conflict("job has no protected environment"),
            Refusal::EnvironmentGone => Self::conflict("protected environment no longer exists"),
            Refusal::HeldCode => Self::conflict(rg_core::pull_request::external_head::HELD),
            Refusal::AlreadyApproved => Self::conflict("user already approved this job"),
        }
    }
}

/// The transaction that releases a job asks once more, and may be the first to
/// find its merge group over.
pub(crate) fn not_released(error: anyhow::Error) -> AppError {
    if error.is::<rg_db::ops::pipeline_ops::MergeGroupOver>() {
        return Refusal::GroupOver.into();
    }
    error.into()
}

pub(crate) const NEEDS_PERSON: &str = "a person must approve a protected environment";

/// A decision that was made, or one that could not be: an outage is no refusal.
pub(crate) enum Closed {
    Refused(Refusal),
    Failed(AppError),
}

impl From<Refusal> for Closed {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<AppError> for Closed {
    fn from(error: AppError) -> Self {
        Self::Failed(error)
    }
}

impl From<Closed> for AppError {
    fn from(closed: Closed) -> Self {
        match closed {
            Closed::Refused(refusal) => refusal.into(),
            Closed::Failed(error) => error,
        }
    }
}

/// Who asks.
#[derive(Clone, Copy)]
pub(crate) struct Asker<'a> {
    pub actor_id: Option<i64>,
    /// The access token the request came with, when it came with one.
    pub grant: Option<&'a TokenGrant>,
}

impl Asker<'_> {
    /// A bot signs in with an access token and with nothing else.
    pub fn is_bot(&self) -> bool {
        self.grant.is_some_and(|grant| grant.owner().is_bot())
    }
}

/// What a decision needs to know of the job.
#[derive(Clone, Copy)]
pub(crate) struct GateJob<'a> {
    pub id: i64,
    pub stage_id: i64,
    pub status: &'a str,
    pub when_condition: &'a str,
    pub environment_id: Option<i64>,
}

impl<'a> From<&'a rg_db::entities::pipeline_job::Model> for GateJob<'a> {
    fn from(job: &'a rg_db::entities::pipeline_job::Model) -> Self {
        Self {
            id: job.id,
            stage_id: job.stage_id,
            status: &job.status,
            when_condition: &job.when_condition,
            environment_id: job.environment_id,
        }
    }
}

impl GateJob<'_> {
    fn waits_for(&self) -> Option<GateAction> {
        match self.status {
            "manual" if self.when_condition == "manual" => Some(GateAction::Play),
            "waiting_approval" => Some(GateAction::Approve),
            _ => None,
        }
    }
}

/// The gates of one pipeline, as one person finds them. What does not depend on
/// the job is looked up once, when the first job needs it.
pub(crate) struct Gates<'a> {
    state: &'a AppState,
    repo: &'a repository::Model,
    pipeline: &'a pipeline::Model,
    asker: Asker<'a>,
    stages: Option<Vec<pipeline_stage::Model>>,
    group_over: Option<bool>,
    may_write: Option<bool>,
    may_admin: Option<bool>,
    held: Option<bool>,
    environments: HashMap<i64, Option<ci_environment::Model>>,
}

impl<'a> Gates<'a> {
    pub fn new(
        state: &'a AppState,
        repo: &'a repository::Model,
        pipeline: &'a pipeline::Model,
        asker: Asker<'a>,
    ) -> Self {
        Self {
            state,
            repo,
            pipeline,
            asker,
            stages: None,
            group_over: None,
            may_write: None,
            may_admin: None,
            held: None,
            environments: HashMap::new(),
        }
    }

    /// Whether they may play `job` now.
    pub async fn play(&mut self, job: GateJob<'_>) -> Result<(), Closed> {
        self.stands_at(job, GateAction::Play).await?;
        let actor_id = self.asker.actor_id.ok_or(Refusal::SignIn)?;
        if !self.may_write(actor_id).await? {
            return Err(Refusal::NoWriteAccess.into());
        }
        self.refuse_held_code().await
    }

    /// Whether they may approve `job` now, and the environment they approve.
    pub async fn approve(&mut self, job: GateJob<'_>) -> Result<ci_environment::Model, Closed> {
        self.stands_at(job, GateAction::Approve).await?;
        let actor_id = self.asker.actor_id.ok_or(Refusal::SignIn)?;
        if self.asker.is_bot() {
            return Err(Refusal::NeedsPerson.into());
        }
        let environment = self.environment_to_approve(job, actor_id).await?;
        self.refuse_held_code().await?;
        if self
            .waits_for_others(&environment, job.id, actor_id)
            .await?
        {
            return Err(Refusal::AlreadyApproved.into());
        }
        Ok(environment)
    }

    /// What to tell the one who reads `job`. `None` for a job that waits for
    /// nobody: it is not held at a gate, or its pipeline is over.
    pub async fn answer(&mut self, job: GateJob<'_>) -> Result<Option<JobGateResponse>, AppError> {
        let Some(action) = job.waits_for() else {
            return Ok(None);
        };
        if !is_active_pipeline_work(&self.pipeline.status) {
            return Ok(None);
        }
        let decided = match action {
            GateAction::Play => self.play(job).await,
            GateAction::Approve => self.approve(job).await.map(|_| ()),
        };
        let reason = match decided {
            Ok(()) => None,
            Err(Closed::Refused(refusal)) => Some(refusal.reason()),
            Err(Closed::Failed(error)) => return Err(error),
        };
        Ok(Some(JobGateResponse {
            action,
            allowed: reason.is_none(),
            reason,
        }))
    }

    async fn stands_at(&mut self, job: GateJob<'_>, action: GateAction) -> Result<(), Closed> {
        if job.waits_for() != Some(action) {
            return Err(Refusal::NotWaiting(action).into());
        }
        if self.stages.is_none() {
            self.stages = Some(
                rg_db::ops::pipeline_ops::list_stages_by_pipeline(&self.state.db, self.pipeline.id)
                    .await
                    .map_err(AppError::from)?,
            );
        }
        let stages = self.stages.as_deref().unwrap_or_default();
        if !waits_at_stage(&self.pipeline.status, stages, job.stage_id, action.status()) {
            return Err(Refusal::NotReached.into());
        }
        if self.group_over.is_none() {
            self.group_over = Some(
                rg_db::ops::pipeline_ops::merge_group_is_over(&self.state.db, self.pipeline)
                    .await
                    .map_err(AppError::from)?,
            );
        }
        if self.group_over == Some(true) {
            return Err(Refusal::GroupOver.into());
        }
        Ok(())
    }

    /// Neither the right to write nor that to let a deployment through vouches
    /// for the code it runs.
    async fn refuse_held_code(&mut self) -> Result<(), Closed> {
        if self.is_held().await? {
            return Err(Refusal::HeldCode.into());
        }
        Ok(())
    }

    /// The environment `job` waits for, when `actor_id` may approve it.
    async fn environment_to_approve(
        &mut self,
        job: GateJob<'_>,
        actor_id: i64,
    ) -> Result<ci_environment::Model, Closed> {
        let id = job.environment_id.ok_or(Refusal::NoEnvironment)?;
        let environment = self
            .environment(id)
            .await?
            .ok_or(Refusal::EnvironmentGone)?;
        if !self.may_admin(actor_id).await? {
            // The list is read only where it decides, and an unreadable one is
            // a broken row rather than "nobody is an approver": a refusal would
            // tell an approver who *is* listed that they are not.
            let allowed =
                rg_db::ops::ci_environment_ops::allowed_approver_ids(&self.state.db, &environment)
                    .await
                    .map_err(AppError::from)?;
            if !allowed.contains(&actor_id) {
                return Err(Refusal::NotAnApprover.into());
            }
        }
        Ok(environment)
    }

    /// The environment while it can still admit a job. Deleted, another
    /// repository's or no longer protected: the job waits for what will not
    /// come.
    async fn environment(&mut self, id: i64) -> Result<Option<ci_environment::Model>, AppError> {
        if let Some(known) = self.environments.get(&id) {
            return Ok(known.clone());
        }
        let found =
            match crate::api::ci_environments::environment_in_repo(self.state, self.repo.id, id)
                .await
            {
                Ok(environment) => environment.protected.then_some(environment),
                Err(AppError::NotFound(_)) => None,
                Err(error) => return Err(error),
            };
        self.environments.insert(id, found.clone());
        Ok(found)
    }

    /// Whether `actor_id` has approved the job and it needs more than what it
    /// has. With enough of them, asking again is how a release that failed is
    /// repaired.
    async fn waits_for_others(
        &self,
        environment: &ci_environment::Model,
        job_id: i64,
        actor_id: i64,
    ) -> Result<bool, AppError> {
        let approvers =
            rg_db::ops::ci_environment_ops::live_approver_ids(&self.state.db, job_id).await?;
        if !approvers.contains(&actor_id) {
            return Ok(false);
        }
        let counted = crate::api::ci_environments::authorized_approvals(
            self.state,
            self.repo,
            environment,
            job_id,
        )
        .await?;
        Ok(counted < environment.required_approvals as u64)
    }

    async fn may_write(&mut self, actor_id: i64) -> Result<bool, AppError> {
        if self.may_write.is_none() {
            self.may_write =
                Some(repo_access::may_write(self.state, self.repo, Some(actor_id)).await?);
        }
        Ok(self.may_write == Some(true))
    }

    async fn may_admin(&mut self, actor_id: i64) -> Result<bool, AppError> {
        if self.may_admin.is_none() {
            self.may_admin =
                Some(repo_access::may_admin(self.state, self.repo, Some(actor_id)).await?);
        }
        Ok(self.may_admin == Some(true))
    }

    async fn is_held(&mut self) -> Result<bool, AppError> {
        if self.held.is_none() {
            self.held = Some(
                rg_core::pull_request::external_head::is_held(
                    &self.state.db,
                    self.repo,
                    &self.pipeline.ref_name,
                    &self.pipeline.commit_sha,
                )
                .await?,
            );
        }
        Ok(self.held == Some(true))
    }
}
