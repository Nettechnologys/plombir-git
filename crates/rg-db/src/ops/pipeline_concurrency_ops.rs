//! The queue of a `concurrency.group` (card_e7e839ab9027).
//!
//! A group runs one pipeline at a time. The one with the lowest id among its
//! active pipelines holds the group; any other waits until every pipeline
//! before it has finished. Nothing records that: it follows from the rows, so
//! there is no wake-up to lose and nothing to repair after a restart. It holds
//! because a finished pipeline never becomes active again — a retry is a new
//! one — and because ids are given out under the group's lock
//! ([`acquire_pipeline_concurrency_lock`](super::pipeline_ops::acquire_pipeline_concurrency_lock)):
//! a pipeline whose turn has come keeps it. A job left to stop is written down
//! before its own pipeline has finished, so it takes no turn away either.
//!
//! A pipeline that has finished may have work left that has not stopped. For a
//! job of a registered runner the rows say so ([`await_stop`]): the group stays
//! busy until the runner reports the end of the job, or [`STOP_PATIENCE`] has
//! passed in which it could have ([`keep_holds`]). For the embedded runner they do not: a canceled pipeline of its may
//! have left a container or a process at work, and it looks for those itself
//! before it begins ([`finished_ahead_of`]).
//!
//! Two pipelines are of one group when they have one
//! [`concurrency_key`](crate::concurrency_key::concurrency_key). Everything here
//! and the group's lock compare that key; the name is what people read.
//!
//! As on GitHub, one pipeline waits at most: a newer one takes the place of
//! the one that waited, which is cancelled and says why.
//!
//! # Jobs
//!
//! A job of an Actions workflow may join a group too, by its own `concurrency:`
//! (card_5938062699b0). It is the same queue: a job waits for a pipeline of the
//! group and a pipeline for a job. The place of a job cannot be its id, because
//! it joins when its stage is reached, so it is written down in
//! `pipeline_job_turns` ([`join`]). A job comes after every pipeline the group
//! had by then and before every later one. It holds the group from its turn until
//! it has ended, whatever it does in between, and until it has stopped if it was
//! canceled at work.
//!
//! # Locks
//!
//! Whoever joins a group locks, in this order: the row of all jobs that join
//! one in the repository (a job only), the row of the group, and the pipelines
//! of everybody in the group by id. What each of those pipelines holds is locked
//! after that, as `lock_pipeline_for_transition` orders it. A transition of one
//! pipeline locks no group.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, Query, SimpleExpr};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};

use crate::concurrency_key::concurrency_key;
use crate::entities::{pipeline, pipeline_job, pipeline_job_turn, runner_job_stop};
use crate::ops::pipeline_ops::{self, ACTIVE_WORK_STATUSES};

/// How long a group waits for a registered runner to report that it has stopped
/// a job the server ended.
///
/// A runner asks about its job every fifteen seconds and kills what it runs, so
/// a report that has not come by now is not coming: the runner was killed, or it
/// is of a version that does not ask.
const STOP_PATIENCE: chrono::Duration = chrono::Duration::minutes(5);

/// The longest time without a server that listens which still counts as time in
/// which a runner could report. One listens every ten seconds.
const LONGEST_GAP: chrono::Duration = chrono::Duration::seconds(30);

/// Whether a runner may be at work on a job with this status. On one that was
/// handed out and not started it is not, and once the job has ended its start is
/// refused.
pub(crate) fn is_at_work(status: &str) -> bool {
    status == "running"
}

/// Keep the groups of `jobs` busy, which the caller ends in this transaction and
/// a runner [is at work](is_at_work) on: the group of `pipeline`, theirs, and the
/// one each of them [joined](join) itself. With each job comes its `runner_id`.
///
/// A job of the embedded runner is written down only for a group of its own. What
/// it leaves of a whole pipeline that runner finds by itself
/// ([`finished_ahead_of`]).
pub(crate) async fn await_stop(
    db: &impl ConnectionTrait,
    pipeline: &pipeline::Model,
    jobs: &[(i64, Option<i64>)],
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    // Locked for a caller on MySQL that reads from an older snapshot otherwise.
    let joined: HashSet<i64> = pipeline_job_turn::Entity::find()
        .select_only()
        .column(pipeline_job_turn::Column::JobId)
        .filter(pipeline_job_turn::Column::JobId.is_in(jobs.iter().map(|(id, _)| *id)))
        .lock_exclusive()
        .into_tuple::<i64>()
        .all(db)
        .await
        .context("db: find the jobs to stop that joined a concurrency group")?
        .into_iter()
        .collect();
    let now = Utc::now();
    let stops: Vec<_> = jobs
        .iter()
        .filter(|(job_id, runner_id)| {
            joined.contains(job_id) || pipeline.concurrency_key.is_some() && runner_id.is_some()
        })
        .map(|(job_id, _)| runner_job_stop::ActiveModel {
            job_id: Set(*job_id),
            pipeline_id: Set(pipeline.id),
            repo_id: Set(pipeline.repo_id),
            // No group has an empty key: such a row holds only the job's own.
            concurrency_key: Set(pipeline.concurrency_key.clone().unwrap_or_default()),
            held_until: Set(now + STOP_PATIENCE),
            heard_at: Set(Some(now)),
        })
        .collect();
    if stops.is_empty() {
        return Ok(());
    }
    runner_job_stop::Entity::insert_many(stops)
        .exec_without_returning(db)
        .await
        .context("db: keep a concurrency group busy with the jobs to stop")?;
    Ok(())
}

/// The runner of `job_id` has reported its end, so nothing of it is at work.
pub async fn has_stopped(db: &impl ConnectionTrait, job_id: i64) -> Result<()> {
    runner_job_stop::Entity::delete_by_id(job_id)
        .exec(db)
        .await
        .context("db: free a concurrency group of a job that has stopped")?;
    Ok(())
}

/// The condition, on a row of `runner_job_stops`, that its term is over: a server
/// listened when it was, or after ([`keep_holds`]). Nothing makes such a row hold
/// its group again, whatever the time is and however long nobody listens.
///
/// Until a server has listened the term is not over, even if `held_until` has
/// passed. The runner may have tried to report in vain. A row of an earlier version
/// does not say when one listened, and goes by the time.
fn is_over(now: DateTime<Utc>) -> Condition {
    let column = |column| Expr::col((runner_job_stop::Entity, column));
    let held_until = || column(runner_job_stop::Column::HeldUntil);
    let heard_at = || column(runner_job_stop::Column::HeardAt);
    Condition::any().add(heard_at().gte(held_until())).add(
        Condition::all()
            .add(heard_at().is_null())
            .add(held_until().lte(now)),
    )
}

/// The condition, on a row of `runner_job_stops`, that it keeps its group busy at
/// `now`: that it is not [over](is_over). Spelled out, because the negation of a
/// comparison with no time is not true in SQL.
fn is_holding(now: DateTime<Utc>) -> Condition {
    let column = |column| Expr::col((runner_job_stop::Entity, column));
    let held_until = || column(runner_job_stop::Column::HeldUntil);
    let heard_at = || column(runner_job_stop::Column::HeardAt);
    Condition::any().add(heard_at().lt(held_until())).add(
        Condition::all()
            .add(heard_at().is_null())
            .add(held_until().gt(now)),
    )
}

/// A server listens to the runners now, and `db` takes what they say. If none did
/// for a while, because the database was away or the server stopped, every hold
/// keeps what was left of its term when one last did. A hold whose term has passed
/// while one listened is over from here on.
pub async fn keep_holds(db: &impl ConnectionTrait) -> Result<()> {
    let holds = runner_job_stop::Entity::find()
        .all(db)
        .await
        .context("db: read the holds of concurrency groups")?;
    let now = Utc::now();
    for hold in holds {
        let held_until = match hold.heard_at {
            Some(heard_at) if heard_at >= hold.held_until => continue,
            // Also a clock that was set back.
            Some(heard_at) if (now - heard_at).abs() > LONGEST_GAP => {
                now + (hold.held_until - heard_at)
            }
            _ => hold.held_until,
        };
        // Another server may have done it since, or the runner has reported.
        let heard_at = runner_job_stop::Column::HeardAt;
        let mut kept = runner_job_stop::Entity::update_many()
            .col_expr(heard_at, Expr::value(now))
            .filter(runner_job_stop::Column::JobId.eq(hold.job_id))
            .filter(runner_job_stop::Column::HeldUntil.eq(hold.held_until))
            .filter(match hold.heard_at {
                Some(before) => heard_at.eq(before),
                None => heard_at.is_null(),
            });
        if held_until != hold.held_until {
            kept = kept.col_expr(runner_job_stop::Column::HeldUntil, Expr::value(held_until));
        }
        kept.exec(db)
            .await
            .context("db: keep the hold of a concurrency group")?;
    }
    Ok(())
}

/// Remove the holds that are over. They keep no group busy any more: their runner
/// never reported.
pub async fn forget_overdue_stops(db: &impl ConnectionTrait) -> Result<()> {
    runner_job_stop::Entity::delete_many()
        .filter(is_over(Utc::now()))
        .exec(db)
        .await
        .context("db: remove the holds of concurrency groups that are over")?;
    Ok(())
}

/// Remove the places of jobs that have ended and stopped, `most` at a time. Whoever
/// joins a group clears it; this is for the groups nobody joins again, such as one
/// named after a commit.
///
/// Row by row, so that nothing is held while another transaction joins.
pub async fn forget_ended_jobs(db: &impl ConnectionTrait, most: u64) -> Result<()> {
    let ended: Vec<i64> = pipeline_job_turn::Entity::find()
        .select_only()
        .column(pipeline_job_turn::Column::JobId)
        .filter(counts(&Alias::new("pipeline_job_turns")).not())
        .order_by_asc(pipeline_job_turn::Column::JobId)
        .limit(most)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the places of ended jobs in concurrency groups")?;
    for job in ended {
        pipeline_job_turn::Entity::delete_by_id(job)
            .exec(db)
            .await
            .context("db: remove the place of an ended job in its concurrency group")?;
    }
    Ok(())
}

/// The condition, on the row of `pipeline_job_turns` called `turn`, that its job
/// is active or left to stop. Any other row counts for nothing.
fn counts(turn: &Alias) -> SimpleExpr {
    let job = Alias::new("turn_job");
    let job_of_the_turn = || Expr::col((turn.clone(), pipeline_job_turn::Column::JobId));
    let mut active = Query::select();
    active
        .column((job.clone(), pipeline_job::Column::Id))
        .from_as(pipeline_job::Entity, job.clone())
        .and_where(job_of_the_turn().equals((job.clone(), pipeline_job::Column::Id)))
        .and_where(Expr::col((job, pipeline_job::Column::Status)).is_in(ACTIVE_WORK_STATUSES));
    let mut stopping = Query::select();
    stopping
        .column((runner_job_stop::Entity, runner_job_stop::Column::JobId))
        .from(runner_job_stop::Entity)
        .and_where(
            job_of_the_turn().equals((runner_job_stop::Entity, runner_job_stop::Column::JobId)),
        )
        .cond_where(is_holding(Utc::now()));
    Expr::exists(active).or(Expr::exists(stopping))
}

/// The condition, on a row of `pipeline_jobs`, that nobody comes before the job in
/// the group it [joined](join): no pipeline that is active or has a job left to
/// stop, and no other job. A job that joined none always meets it.
pub(crate) fn job_has_its_turn() -> SimpleExpr {
    let (turn, earlier) = (Alias::new("turn"), Alias::new("earlier"));
    let mine = |column| Expr::col((turn.clone(), column));
    let its = |column| Expr::col((earlier.clone(), column));
    let mut pipelines = Query::select();
    pipelines
        .column((earlier.clone(), pipeline::Column::Id))
        .from_as(pipeline::Entity, earlier.clone())
        .and_where(
            mine(pipeline_job_turn::Column::RepoId)
                .equals((earlier.clone(), pipeline::Column::RepoId)),
        )
        .and_where(
            mine(pipeline_job_turn::Column::ConcurrencyKey)
                .equals((earlier.clone(), pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::Id))
                .lte(mine(pipeline_job_turn::Column::AfterPipeline)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::Status)).is_in(ACTIVE_WORK_STATUSES),
        );
    let stop = |column| Expr::col((runner_job_stop::Entity, column));
    let mut stopping = Query::select();
    stopping
        .column((runner_job_stop::Entity, runner_job_stop::Column::JobId))
        .from(runner_job_stop::Entity)
        .and_where(
            stop(runner_job_stop::Column::RepoId)
                .equals((turn.clone(), pipeline_job_turn::Column::RepoId)),
        )
        .and_where(
            stop(runner_job_stop::Column::ConcurrencyKey)
                .equals((turn.clone(), pipeline_job_turn::Column::ConcurrencyKey)),
        )
        .and_where(
            stop(runner_job_stop::Column::PipelineId)
                .lte(mine(pipeline_job_turn::Column::AfterPipeline)),
        )
        .cond_where(is_holding(Utc::now()));
    let mut jobs = Query::select();
    jobs.column((earlier.clone(), pipeline_job_turn::Column::JobId))
        .from_as(pipeline_job_turn::Entity, earlier.clone())
        .and_where(
            its(pipeline_job_turn::Column::RepoId)
                .equals((turn.clone(), pipeline_job_turn::Column::RepoId)),
        )
        .and_where(
            its(pipeline_job_turn::Column::ConcurrencyKey)
                .equals((turn.clone(), pipeline_job_turn::Column::ConcurrencyKey)),
        )
        .and_where(its(pipeline_job_turn::Column::Place).lt(mine(pipeline_job_turn::Column::Place)))
        .and_where(counts(&earlier));
    let mut waiting = Query::select();
    waiting
        .column((turn.clone(), pipeline_job_turn::Column::JobId))
        .from_as(pipeline_job_turn::Entity, turn.clone())
        .and_where(
            mine(pipeline_job_turn::Column::JobId)
                .equals((pipeline_job::Entity, pipeline_job::Column::Id)),
        )
        .and_where(
            Expr::exists(pipelines)
                .or(Expr::exists(stopping))
                .or(Expr::exists(jobs)),
        );
    Expr::exists(waiting).not()
}

/// The condition, on a row of `pipelines`, that nobody comes before it in its
/// group: no earlier pipeline that is active or has a job left to stop, and no
/// job that [joined](join) before the pipeline was there. A pipeline without a
/// group always meets it.
pub(crate) fn has_its_turn() -> SimpleExpr {
    let earlier = Alias::new("earlier");
    let mut ahead = Query::select();
    ahead
        .column((earlier.clone(), pipeline::Column::Id))
        .from_as(pipeline::Entity, earlier.clone())
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::RepoId))
                .equals((pipeline::Entity, pipeline::Column::RepoId)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::ConcurrencyKey))
                .equals((pipeline::Entity, pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            Expr::col((earlier.clone(), pipeline::Column::Id))
                .lt(Expr::col((pipeline::Entity, pipeline::Column::Id))),
        )
        .and_where(Expr::col((earlier, pipeline::Column::Status)).is_in(ACTIVE_WORK_STATUSES));
    let stop = |column| Expr::col((runner_job_stop::Entity, column));
    let mut stopping = Query::select();
    stopping
        .column((runner_job_stop::Entity, runner_job_stop::Column::JobId))
        .from(runner_job_stop::Entity)
        .and_where(
            stop(runner_job_stop::Column::RepoId)
                .equals((pipeline::Entity, pipeline::Column::RepoId)),
        )
        .and_where(
            stop(runner_job_stop::Column::ConcurrencyKey)
                .equals((pipeline::Entity, pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            stop(runner_job_stop::Column::PipelineId)
                .lt(Expr::col((pipeline::Entity, pipeline::Column::Id))),
        )
        .cond_where(is_holding(Utc::now()));
    let turn = Alias::new("turn");
    let mut jobs = Query::select();
    jobs.column((turn.clone(), pipeline_job_turn::Column::JobId))
        .from_as(pipeline_job_turn::Entity, turn.clone())
        .and_where(
            Expr::col((turn.clone(), pipeline_job_turn::Column::RepoId))
                .equals((pipeline::Entity, pipeline::Column::RepoId)),
        )
        .and_where(
            Expr::col((turn.clone(), pipeline_job_turn::Column::ConcurrencyKey))
                .equals((pipeline::Entity, pipeline::Column::ConcurrencyKey)),
        )
        .and_where(
            Expr::col((turn.clone(), pipeline_job_turn::Column::AfterPipeline))
                .lt(Expr::col((pipeline::Entity, pipeline::Column::Id))),
        )
        .and_where(counts(&turn));
    Expr::exists(ahead)
        .not()
        .and(Expr::exists(stopping).not())
        .and(Expr::exists(jobs).not())
}

/// What a pipeline is run for. Another one of the same event for another commit of the
/// same ref does the same work, and makes up for it if its commit is newer. Another
/// event starts other workflows, and so does another entry of the schedule.
#[derive(Clone, Copy, Debug)]
pub struct Errand<'a> {
    pub commit_sha: &'a str,
    pub ref_name: &'a str,
    pub trigger_type: &'a str,
    pub schedule_workflow: Option<&'a str>,
    pub schedule_cron: Option<&'a str>,
}

impl<'a> From<&'a pipeline::Model> for Errand<'a> {
    fn from(pipeline: &'a pipeline::Model) -> Self {
        Self {
            commit_sha: &pipeline.commit_sha,
            ref_name: &pipeline.ref_name,
            trigger_type: &pipeline.trigger_type,
            schedule_workflow: pipeline.schedule_workflow.as_deref(),
            schedule_cron: pipeline.schedule_cron.as_deref(),
        }
    }
}

/// The pipelines in the queue of `group`, themselves or with a job, that are on
/// `errand` for another commit, with that commit, by id.
pub async fn others_on_errand(
    db: &impl ConnectionTrait,
    repo_id: i64,
    group: &str,
    errand: Errand<'_>,
) -> Result<Vec<(i64, String)>> {
    let members = members(db, repo_id, &concurrency_key(group)).await?;
    others_among(db, &members, errand).await
}

async fn others_among(
    db: &impl ConnectionTrait,
    members: &[Member],
    errand: Errand<'_>,
) -> Result<Vec<(i64, String)>> {
    let ids: BTreeSet<i64> = members.iter().map(|member| member.pipeline_id).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let pipelines = pipeline::Entity::find()
        .filter(pipeline::Column::Id.is_in(ids))
        .order_by_asc(pipeline::Column::Id)
        .all(db)
        .await
        .context("db: read the pipelines of a concurrency group")?;
    Ok(pipelines
        .into_iter()
        .filter(|other| {
            let other = Errand::from(other);
            other.ref_name == errand.ref_name
                && other.commit_sha != errand.commit_sha
                && other.trigger_type == errand.trigger_type
                && other.schedule_workflow == errand.schedule_workflow
                && other.schedule_cron == errand.schedule_cron
        })
        .map(|other| (other.id, other.commit_sha))
        .collect())
}

/// The [others](others_on_errand) as they were when git was read for them, which is
/// before the group is locked.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    pub others: Vec<i64>,
    /// Those of them that are for a newer commit.
    pub newer: Vec<i64>,
}

/// How somebody who joins a group stands to the [others](others_on_errand) there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    InTime,
    /// This pipeline is for a newer commit.
    Late(i64),
    /// One has come that was not [seen](Seen).
    Unseen,
}

impl Seen {
    /// `others` are those that are there now, under the group's lock.
    pub fn compare(&self, others: &[(i64, String)]) -> Standing {
        let newer = others.iter().rev().find(|(id, _)| self.newer.contains(id));
        if let Some((id, _)) = newer {
            return Standing::Late(*id);
        }
        if others.iter().any(|(id, _)| !self.others.contains(id)) {
            return Standing::Unseen;
        }
        Standing::InTime
    }
}

/// Somebody in the queue of a group: a pipeline, or a job of one.
#[derive(Clone, Copy, Debug)]
struct Member {
    pipeline_id: i64,
    job_id: Option<i64>,
    /// Where it stands: the last pipeline it does not come before, and its place
    /// among the jobs after that one.
    stands: (i64, i64),
}

/// Everybody who is active in the group `key`, in the order of the queue. The
/// first one holds the group, unless something is left to stop.
async fn members(db: &impl ConnectionTrait, repo_id: i64, key: &str) -> Result<Vec<Member>> {
    let pipelines: Vec<i64> = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::ConcurrencyKey.eq(key))
        .filter(pipeline::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .into_tuple()
        .all(db)
        .await
        .context("db: find the active pipelines of a concurrency group")?;
    let turns = pipeline_job_turn::Entity::find()
        .inner_join(pipeline_job::Entity)
        .filter(pipeline_job_turn::Column::RepoId.eq(repo_id))
        .filter(pipeline_job_turn::Column::ConcurrencyKey.eq(key))
        .filter(pipeline_job::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .all(db)
        .await
        .context("db: find the active jobs of a concurrency group")?;
    let mut members: Vec<Member> = pipelines
        .into_iter()
        .map(|id| Member {
            pipeline_id: id,
            job_id: None,
            stands: (id, 0),
        })
        .chain(turns.iter().map(|turn| Member {
            pipeline_id: turn.pipeline_id,
            job_id: Some(turn.job_id),
            stands: stands(turn),
        }))
        .collect();
    members.sort_by_key(|member| member.stands);
    Ok(members)
}

/// Where the job of `turn` stands in its group.
fn stands(turn: &pipeline_job_turn::Model) -> (i64, i64) {
    (turn.after_pipeline, turn.place)
}

/// For each of `pipelines` that waits for its group, the pipeline that holds
/// the group: an active one, one with a job left to stop, or the one whose job
/// holds it.
pub async fn waits_for(
    db: &impl ConnectionTrait,
    pipelines: &[pipeline::Model],
) -> Result<HashMap<i64, i64>> {
    let waiting: Vec<(&pipeline::Model, &str)> = pipelines
        .iter()
        .filter(|pipeline| pipeline_ops::is_active_pipeline_work(&pipeline.status))
        .filter_map(|pipeline| Some((pipeline, pipeline.concurrency_key.as_deref()?)))
        .collect();
    if waiting.is_empty() {
        return Ok(HashMap::new());
    }
    let repos: BTreeSet<i64> = waiting.iter().map(|(row, _)| row.repo_id).collect();
    let keys: BTreeSet<&str> = waiting.iter().map(|(_, key)| *key).collect();
    // The last pipeline it does not come before, the pipeline, and the group.
    let mut holders: Vec<(i64, i64, i64, Option<String>)> = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .column(pipeline::Column::RepoId)
        .column(pipeline::Column::ConcurrencyKey)
        .filter(pipeline::Column::RepoId.is_in(repos.iter().copied()))
        .filter(pipeline::Column::ConcurrencyKey.is_in(keys.iter().copied()))
        .filter(pipeline::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .into_tuple::<(i64, i64, Option<String>)>()
        .all(db)
        .await
        .context("db: find the pipelines that hold a concurrency group")?
        .into_iter()
        .map(|(id, repo_id, key)| (id, id, repo_id, key))
        .collect();
    let stopping: Vec<runner_job_stop::Model> = runner_job_stop::Entity::find()
        .filter(runner_job_stop::Column::RepoId.is_in(repos.iter().copied()))
        .filter(runner_job_stop::Column::ConcurrencyKey.is_in(keys.iter().copied()))
        .filter(is_holding(Utc::now()))
        .all(db)
        .await
        .context("db: find the jobs left to stop in a concurrency group")?;
    holders.extend(stopping.into_iter().map(|stop| {
        let id = stop.pipeline_id;
        (id, id, stop.repo_id, Some(stop.concurrency_key))
    }));
    let turns = pipeline_job_turn::Entity::find()
        .filter(pipeline_job_turn::Column::RepoId.is_in(repos))
        .filter(pipeline_job_turn::Column::ConcurrencyKey.is_in(keys))
        .filter(counts(&Alias::new("pipeline_job_turns")))
        .all(db)
        .await
        .context("db: find the jobs that hold a concurrency group")?;
    holders.extend(turns.into_iter().map(|turn| {
        let key = Some(turn.concurrency_key);
        (turn.after_pipeline, turn.pipeline_id, turn.repo_id, key)
    }));
    Ok(waiting
        .into_iter()
        .filter_map(|(row, key)| {
            holders
                .iter()
                .filter(|(stands, _, repo_id, held)| {
                    *stands < row.id && *repo_id == row.repo_id && held.as_deref() == Some(key)
                })
                .min_by_key(|(stands, ..)| *stands)
                .map(|(_, holder, ..)| (row.id, *holder))
        })
        .collect())
}

/// For each of `jobs` that waits for the group it [joined](join), the pipeline
/// that holds the group, or whose job does. Nothing about any other job.
pub async fn jobs_wait_for(
    db: &impl ConnectionTrait,
    jobs: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, i64>> {
    let waiting = pipeline_job_turn::Entity::find()
        .inner_join(pipeline_job::Entity)
        .filter(pipeline_job_turn::Column::JobId.is_in(jobs))
        .filter(pipeline_job::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .filter(job_has_its_turn().not())
        .all(db)
        .await
        .context("db: find the jobs that wait for a concurrency group")?;
    let mut holders = HashMap::with_capacity(waiting.len());
    for turn in waiting {
        let ahead = members(db, turn.repo_id, &turn.concurrency_key)
            .await?
            .into_iter()
            .find(|member| member.stands < stands(&turn))
            .map(|member| member.pipeline_id);
        let holder = match ahead {
            Some(holder) => Some(holder),
            None => left_to_stop_ahead_of(db, &turn).await?,
        };
        // Whoever it was may have ended since.
        holders.extend(holder.map(|holder| (turn.job_id, holder)));
    }
    Ok(holders)
}

/// Whether nothing more happens to a pipeline that shows no gate unless somebody
/// approves a job of it: of the stage it has come to, one job waits for an approval
/// and every other that is left waits for the group this pipeline holds with it.
pub async fn waits_only_for_an_approval(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<bool> {
    let stages = pipeline_ops::list_stages_by_pipeline(db, pipeline_id).await?;
    let Some(stage) = stages
        .iter()
        .filter(|stage| pipeline_ops::is_active_pipeline_work(&stage.status))
        .min_by_key(|stage| stage.stage_order)
    else {
        return Ok(false);
    };
    let left: Vec<(i64, String)> = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .column(pipeline_job::Column::Status)
        .filter(pipeline_job::Column::StageId.eq(stage.id))
        .filter(pipeline_job::Column::Status.is_in(ACTIVE_WORK_STATUSES))
        .into_tuple()
        .all(db)
        .await
        .context("db: find what is left of a stage")?;
    let (to_approve, others): (Vec<_>, Vec<_>) = left
        .into_iter()
        .partition(|(_, status)| status == "waiting_approval");
    if to_approve.is_empty() || others.iter().any(|(_, status)| status != "pending") {
        return Ok(false);
    }
    let holders = jobs_wait_for(db, others.iter().map(|(id, _)| *id)).await?;
    Ok(others
        .iter()
        .all(|(id, _)| holders.get(id) == Some(&pipeline_id)))
}

/// A pipeline before `turn` in its group with a job left to stop.
async fn left_to_stop_ahead_of(
    db: &impl ConnectionTrait,
    turn: &pipeline_job_turn::Model,
) -> Result<Option<i64>> {
    let of_a_pipeline = runner_job_stop::Entity::find()
        .filter(runner_job_stop::Column::RepoId.eq(turn.repo_id))
        .filter(runner_job_stop::Column::ConcurrencyKey.eq(turn.concurrency_key.as_str()))
        .filter(runner_job_stop::Column::PipelineId.lte(turn.after_pipeline))
        .filter(is_holding(Utc::now()))
        .order_by_asc(runner_job_stop::Column::PipelineId)
        .one(db)
        .await
        .context("db: find a job left to stop ahead of another")?;
    if let Some(stop) = of_a_pipeline {
        return Ok(Some(stop.pipeline_id));
    }
    let of_a_job = pipeline_job_turn::Entity::find()
        .filter(pipeline_job_turn::Column::RepoId.eq(turn.repo_id))
        .filter(pipeline_job_turn::Column::ConcurrencyKey.eq(turn.concurrency_key.as_str()))
        .filter(pipeline_job_turn::Column::Place.lt(turn.place))
        .filter(counts(&Alias::new("pipeline_job_turns")))
        .order_by_asc(pipeline_job_turn::Column::Place)
        .one(db)
        .await
        .context("db: find a job of the group left to stop ahead of another")?;
    Ok(of_a_job.map(|turn| turn.pipeline_id))
}

/// The place of the job `job_id` in the group it [joined](join), if it did.
pub async fn turn_of_job(
    db: &impl ConnectionTrait,
    job_id: i64,
) -> Result<Option<pipeline_job_turn::Model>> {
    pipeline_job_turn::Entity::find_by_id(job_id)
        .one(db)
        .await
        .context("db: read the place of a job in its concurrency group")
}

/// Those of `candidates` that have finished and are pipelines of the group `key`
/// up to `last`.
///
/// For the rows they hold nothing up any more. Whether something the embedded
/// runner started for them is still at work is not in the database.
pub async fn finished_ahead_of(
    db: &impl ConnectionTrait,
    repo_id: i64,
    key: &str,
    last: i64,
    candidates: impl IntoIterator<Item = i64>,
) -> Result<Vec<i64>> {
    let earlier: Vec<i64> = candidates
        .into_iter()
        .filter(|candidate| *candidate <= last)
        .collect();
    if earlier.is_empty() {
        return Ok(Vec::new());
    }
    pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::Id.is_in(earlier))
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::ConcurrencyKey.eq(key))
        .filter(pipeline::Column::Status.is_not_in(ACTIVE_WORK_STATUSES))
        .order_by_asc(pipeline::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the finished pipelines of a concurrency group")
}

/// What the log of a job says that came late to `group`, for `reason`.
pub fn came_late(group: &str, reason: &str) -> String {
    format!(
        "Canceled before it started: it came late to the concurrency group '{group}'; {reason}."
    )
}

/// Cancel `pipeline_id`, which the caller has added to `group` in this transaction, for
/// `reason`: it came late and is not to run.
pub async fn give_way(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
    group: &str,
    reason: &str,
) -> Result<()> {
    let reason = came_late(group, reason);
    pipeline_ops::cancel_waiting_pipeline_in_transaction(db, pipeline_id, &reason)
        .await
        .with_context(|| format!("db: cancel late pipeline {pipeline_id}"))?;
    Ok(())
}

/// Begin a transaction that joins a concurrency group. It locks the pipelines of
/// others and then reads what they hold, which has to be what the last one to
/// change them left: a snapshot taken before the wait would not show it.
pub async fn begin_joining(db: &DatabaseConnection) -> Result<DatabaseTransaction> {
    super::runner_ops::begin_reading_committed(db).await
}

/// A pipeline that ended because somebody joined a group. Or that goes on by it, and
/// is active: it waited for a person with the job it lost, and no runner has it.
#[derive(Clone, Debug)]
pub struct EndedPipeline {
    pub pipeline: pipeline::Model,
    /// Its last job was canceled alone, and the pipeline came to its end by that:
    /// whoever joined owes it what follows a finish. Otherwise the pipeline was
    /// canceled as a whole.
    pub by_its_last_job: bool,
}

/// Who joins a concurrency group, and how.
#[derive(Clone, Copy, Debug)]
pub struct Joining<'a> {
    pub group: &'a str,
    /// `cancel-in-progress`: also whoever holds the group is canceled.
    pub cancel_in_progress: bool,
    /// Whether to roll up the pipeline of a job canceled alone. The embedded
    /// runner does it itself as it walks its pipeline, and tells about the end. One
    /// that waits for a person has no such runner, and is rolled up in any case.
    pub roll_up: bool,
}

/// How a job joins a concurrency group.
#[derive(Clone, Copy, Debug)]
pub struct JobJoining<'a> {
    pub joining: Joining<'a>,
    /// Whom the job leaves alone if they are for a newer commit. `None` for a run that
    /// a person asked for: it takes its place whatever is there.
    pub seen: Option<&'a Seen>,
    /// Whether to come back with [`Joined::Unseen`], or join all the same.
    pub looks_again: bool,
}

/// Make room in the queue of a group for one more pipeline: cancel the ones that
/// wait, pipelines and jobs, and leave the one that holds the group alone unless
/// [`Joining::cancel_in_progress`]. Answers those that ended by it, once it is
/// committed.
///
/// The caller holds the group's lock and adds its pipeline in the same
/// transaction, which it began with [`begin_joining`].
pub async fn make_room_for_a_pipeline(
    tx: &DatabaseTransaction,
    repo_id: i64,
    joining: Joining<'_>,
) -> Result<Vec<EndedPipeline>> {
    let key = concurrency_key(joining.group);
    let queue = lock_members(tx, repo_id, &key, None).await?;
    make_room(tx, &queue, joining, "pipeline").await
}

/// Lock the pipelines of everybody in a group, and `own`, by id. Until the
/// transaction ends none of them finishes for anybody, so who does not hold the
/// group now cannot begin.
async fn lock_members(
    tx: &DatabaseTransaction,
    repo_id: i64,
    key: &str,
    own: Option<i64>,
) -> Result<Vec<Member>> {
    let found = members(tx, repo_id, key).await?;
    let pipelines: BTreeSet<i64> = found
        .iter()
        .map(|member| member.pipeline_id)
        .chain(own)
        .collect();
    for id in pipelines {
        pipeline::Entity::find_by_id(id)
            .lock_exclusive()
            .one(tx)
            .await
            .context("db: lock a pipeline of a concurrency group")?;
    }
    // Some may have ended before they were locked. Nobody has joined.
    members(tx, repo_id, key).await
}

/// Cancel those of `queue` that wait for the group, and with
/// `cancel_in_progress` the one that holds it, for `newcomer`.
async fn make_room(
    tx: &DatabaseTransaction,
    queue: &[Member],
    joining: Joining<'_>,
    newcomer: &str,
) -> Result<Vec<EndedPipeline>> {
    let Joining {
        group,
        cancel_in_progress,
        roll_up,
    } = joining;
    let reason = if cancel_in_progress {
        format!(
            "Canceled: a newer {newcomer} joined the concurrency group '{group}', and its \
             cancel-in-progress is on."
        )
    } else {
        format!(
            "Canceled before it started: a newer {newcomer} of the concurrency group '{group}' \
             took its place in the queue."
        )
    };
    let mut ended = Vec::new();
    let mut leaving: Vec<Member> = queue
        .iter()
        .skip(usize::from(!cancel_in_progress))
        .copied()
        .collect();
    leaving.sort_by_key(|member| (member.pipeline_id, member.job_id));
    for member in leaving {
        let canceled = match member.job_id {
            None => cancel_pipeline(tx, member.pipeline_id, cancel_in_progress, &reason).await,
            Some(job_id) => cancel_job(tx, member.pipeline_id, job_id, &reason, roll_up).await,
        };
        ended.extend(canceled.with_context(|| {
            format!(
                "db: cancel pipeline {} of concurrency group '{group}', or a job of it",
                member.pipeline_id
            )
        })?);
    }
    Ok(ended)
}

async fn cancel_pipeline(
    tx: &DatabaseTransaction,
    pipeline_id: i64,
    may_have_begun: bool,
    reason: &str,
) -> Result<Option<EndedPipeline>> {
    // The reason would take the place of what a job that runs has logged.
    let canceled = if may_have_begun {
        pipeline_ops::cancel_pipeline_chain_in_transaction(tx, pipeline_id).await?
    } else {
        pipeline_ops::cancel_waiting_pipeline_in_transaction(tx, pipeline_id, reason).await?
    };
    if !canceled {
        return Ok(None);
    }
    let pipeline = pipeline_ops::get_pipeline(tx, pipeline_id).await?;
    Ok(pipeline.map(|pipeline| EndedPipeline {
        pipeline,
        by_its_last_job: false,
    }))
}

/// Cancel one job. The others of its pipeline go on, those that need it by what
/// their `if:` says of a canceled job. The pipeline is locked.
async fn cancel_job(
    tx: &DatabaseTransaction,
    pipeline_id: i64,
    job_id: i64,
    reason: &str,
    roll_up: bool,
) -> Result<Option<EndedPipeline>> {
    let job = pipeline_job::Entity::find_by_id(job_id)
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock a job to cancel")?
        .filter(|job| pipeline_ops::is_active_pipeline_work(&job.status));
    let Some(job) = job else {
        return Ok(None);
    };
    let missing = |what: &str| format!("the {what} of job {job_id} is gone");
    if is_at_work(&job.status) {
        let pipeline = pipeline_ops::get_pipeline(tx, pipeline_id)
            .await?
            .with_context(|| missing("pipeline"))?;
        await_stop(tx, &pipeline, &[(job.id, job.runner_id)]).await?;
    }
    let now = Utc::now().naive_utc();
    pipeline_ops::update_job_result(tx, job.id, "canceled", None, None, None, Some(now)).await?;
    pipeline_ops::log_reason_of_end(tx, &job, reason).await?;
    let stage = pipeline_ops::get_stage_by_id(tx, job.stage_id)
        .await?
        .with_context(|| missing("stage"))?;
    let is_parked = pipeline_ops::is_at_gate(&stage.status);
    if !roll_up && !is_parked {
        return Ok(None);
    }
    if let Some(pipeline) = super::pipeline_matrix_ops::roll_up(tx, &stage).await? {
        return Ok(Some(EndedPipeline {
            pipeline,
            by_its_last_job: true,
        }));
    }
    if !is_parked || !pipeline_ops::go_on_past_a_gate(tx, pipeline_id).await? {
        return Ok(None);
    }
    let pipeline = pipeline_ops::get_pipeline(tx, pipeline_id).await?;
    Ok(pipeline.map(|pipeline| EndedPipeline {
        pipeline,
        by_its_last_job: false,
    }))
}

/// The row of `pipeline_concurrency_locks` that every job of a repository locks
/// before the one of its group. Two jobs that join two groups at once and lock no
/// pipeline in common, as in a circle of four, would each miss that the other
/// closes it ([`closes_a_circle`]). No group has this key: theirs are digests.
const JOBS_THAT_JOIN: &str = "jobs";

/// Lock what the job `job` of the pipeline `pipeline_id` joins `group` under. The
/// first thing its transaction does ([`begin_joining`]).
pub(crate) async fn lock_to_join(
    tx: &DatabaseTransaction,
    repo_id: i64,
    pipeline_id: i64,
    group: &str,
) -> Result<Queue> {
    let key = concurrency_key(group);
    pipeline_ops::lock_concurrency_key(tx, repo_id, JOBS_THAT_JOIN).await?;
    pipeline_ops::lock_concurrency_key(tx, repo_id, &key).await?;
    let members = lock_members(tx, repo_id, &key, Some(pipeline_id)).await?;
    Ok(Queue {
        repo_id,
        pipeline_id,
        key,
        members,
    })
}

/// The queue of a group a job is about to join, locked ([`lock_to_join`]).
pub(crate) struct Queue {
    repo_id: i64,
    pipeline_id: i64,
    key: String,
    members: Vec<Member>,
}

/// What came of [`join`].
pub(crate) enum Joined {
    /// The job is in the queue, and these ended by it.
    In(Vec<EndedPipeline>),
    /// This pipeline is in the group for a newer commit. Nothing is written.
    Late(i64),
    /// Somebody is there who was not [seen](Seen). Nothing is written.
    Unseen,
    /// It would wait for ever, for this reason. Nothing is written.
    Never(String),
}

/// Put a job into the queue of a group, unless somebody is there for a newer commit
/// ([`JobJoining::seen`]): at once at its head when nobody is
/// there, else behind the one that holds it, in the place of whoever waited.
///
/// Refused when the job would wait for itself. That is a job of the group its own
/// pipeline holds, and a circle: this pipeline holds a group a job of another one
/// waits for, which holds the group this job is to wait for, however many stand
/// between. Nobody in a circle would ever finish, and GitHub refuses the job that
/// closes one too. Only a pipeline can be a part of it. A job that holds a group
/// waits for no other, so it comes to its end, and so do the variants of a matrix
/// that wait for each other.
pub(crate) async fn join(
    tx: &DatabaseTransaction,
    queue: Queue,
    job: &pipeline_job::Model,
    how: JobJoining<'_>,
) -> Result<Joined> {
    let JobJoining {
        joining,
        seen,
        looks_again,
    } = how;
    let Queue {
        repo_id,
        pipeline_id,
        key,
        members,
    } = queue;
    let group = joining.group;
    let own = members
        .iter()
        .any(|member| member.job_id.is_none() && member.pipeline_id == pipeline_id);
    if own {
        return Ok(Joined::Never(format!(
            "its concurrency group '{group}' is the one of its own pipeline, which holds it until \
             every job has finished: the job would wait for itself. Give one of them another group"
        )));
    }
    if let Some(seen) = seen {
        let own = pipeline_ops::get_pipeline(tx, pipeline_id)
            .await?
            .with_context(|| format!("the pipeline of job {} is gone", job.id))?;
        match seen.compare(&others_among(tx, &members, Errand::from(&own)).await?) {
            Standing::Late(newer) => return Ok(Joined::Late(newer)),
            Standing::Unseen if looks_again => return Ok(Joined::Unseen),
            Standing::Unseen | Standing::InTime => {}
        }
    }
    if !joining.cancel_in_progress {
        if let Some(holder) = members.first().filter(|member| member.job_id.is_none()) {
            if closes_a_circle(tx, repo_id, pipeline_id, holder.pipeline_id).await? {
                return Ok(Joined::Never(format!(
                    "its concurrency group '{group}' is held by pipeline #{}, which waits for the \
                     concurrency group of this pipeline: neither would ever finish",
                    holder.pipeline_id
                )));
            }
        }
    }
    let ended = make_room(tx, &members, joining, "job").await?;
    forget_ended_turns(tx, repo_id, &key).await?;
    let after_pipeline = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .filter(pipeline::Column::ConcurrencyKey.eq(key.as_str()))
        .order_by_desc(pipeline::Column::Id)
        .limit(1)
        .into_tuple::<i64>()
        .one(tx)
        .await
        .context("db: find the last pipeline of a concurrency group")?;
    let last = pipeline_job_turn::Entity::find()
        .filter(pipeline_job_turn::Column::RepoId.eq(repo_id))
        .filter(pipeline_job_turn::Column::ConcurrencyKey.eq(key.as_str()))
        .order_by_desc(pipeline_job_turn::Column::Place)
        .limit(1)
        .one(tx)
        .await
        .context("db: find the last job of a concurrency group")?;
    let turn = pipeline_job_turn::ActiveModel {
        job_id: Set(job.id),
        pipeline_id: Set(pipeline_id),
        repo_id: Set(repo_id),
        concurrency_key: Set(key),
        after_pipeline: Set(after_pipeline.unwrap_or(0)),
        place: Set(last.map_or(0, |turn| turn.place) + 1),
    };
    pipeline_job_turn::Entity::insert(turn)
        .exec_without_returning(tx)
        .await
        .context("db: put a job into the queue of its concurrency group")?;
    Ok(Joined::In(ended))
}

/// Whether the pipeline `holder`, which holds a group, waits for `pipeline_id` to
/// finish: a job of it waits for the group of a pipeline that is this one, or
/// that waits for it in turn.
async fn closes_a_circle(
    tx: &DatabaseTransaction,
    repo_id: i64,
    pipeline_id: i64,
    holder: i64,
) -> Result<bool> {
    let mut asked = HashSet::new();
    let mut to_ask = vec![holder];
    while let Some(waiting) = to_ask.pop() {
        if waiting == pipeline_id {
            return Ok(true);
        }
        if !asked.insert(waiting) {
            continue;
        }
        let turns = pipeline_job_turn::Entity::find()
            .inner_join(pipeline_job::Entity)
            .filter(pipeline_job_turn::Column::PipelineId.eq(waiting))
            .filter(pipeline_job::Column::Status.is_in(ACTIVE_WORK_STATUSES))
            .all(tx)
            .await
            .context("db: find the jobs of a pipeline in concurrency groups")?;
        for turn in turns {
            let first = members(tx, repo_id, &turn.concurrency_key).await?;
            to_ask.extend(
                first
                    .first()
                    .filter(|first| first.job_id.is_none())
                    .map(|first| first.pipeline_id),
            );
        }
    }
    Ok(false)
}

/// Remove the places of a group whose jobs have ended and stopped. The caller
/// holds the group's lock.
async fn forget_ended_turns(tx: &DatabaseTransaction, repo_id: i64, key: &str) -> Result<()> {
    let ended: Vec<i64> = pipeline_job_turn::Entity::find()
        .select_only()
        .column(pipeline_job_turn::Column::JobId)
        .filter(pipeline_job_turn::Column::RepoId.eq(repo_id))
        .filter(pipeline_job_turn::Column::ConcurrencyKey.eq(key))
        .filter(counts(&Alias::new("pipeline_job_turns")).not())
        .into_tuple()
        .all(tx)
        .await
        .context("db: find the ended jobs of a concurrency group")?;
    pipeline_job_turn::Entity::delete_many()
        .filter(pipeline_job_turn::Column::JobId.is_in(ended))
        .exec(tx)
        .await
        .context("db: remove the ended jobs of a concurrency group")?;
    Ok(())
}
