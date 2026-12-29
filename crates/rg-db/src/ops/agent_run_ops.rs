//! Database operations for agent runs (ADR-0001 D4, D12).
//!
//! The run row is the durable record that a pull request was written by an
//! agent. The CI gate asks it for every head of every pull request, long after
//! the run's token is gone, so the questions here read the run and never the
//! token.

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::agent_run::{self, Entity as RunEntity, Model as AgentRun};
use crate::entities::agent_run_attempt::{Entity as AttemptEntity, Model as AgentRunAttempt};
use crate::entities::pull_request;
use crate::exact;

/// Both the attempt `attempt_id` and the run it belongs to, if both still exist.
pub async fn find_attempt_and_run(
    db: &DatabaseConnection,
    attempt_id: i64,
) -> Result<Option<(AgentRunAttempt, AgentRun)>> {
    let Some(attempt) = AttemptEntity::find_by_id(attempt_id)
        .one(db)
        .await
        .context("db: find agent run attempt")?
    else {
        return Ok(None);
    };
    let Some(run) = RunEntity::find_by_id(attempt.run_id)
        .one(db)
        .await
        .context("db: find agent run of attempt")?
    else {
        return Ok(None);
    };
    Ok(Some((attempt, run)))
}

/// The run attempt `attempt_id` belongs to, if the attempt still exists.
pub async fn run_of_attempt(db: &DatabaseConnection, attempt_id: i64) -> Result<Option<AgentRun>> {
    Ok(find_attempt_and_run(db, attempt_id)
        .await?
        .map(|(_, run)| run))
}

/// Whether an agent run opened pull request `pr_id`, or iterates on it.
pub async fn is_agent_pull_request(db: &DatabaseConnection, pr_id: i64) -> Result<bool> {
    let runs = RunEntity::find()
        .filter(
            Condition::any()
                .add(agent_run::Column::ResultPullRequestId.eq(pr_id))
                .add(agent_run::Column::PullRequestId.eq(pr_id)),
        )
        .count(db)
        .await
        .context("db: count agent runs of pull request")?;
    Ok(runs > 0)
}

/// Whether an agent run opened, or iterates on, a pull request whose head is
/// the branch `head_branch` of `repository_id`.
pub async fn has_pull_request_from(
    db: &DatabaseConnection,
    repository_id: i64,
    head_branch: &str,
) -> Result<bool> {
    let named_by = |column: agent_run::Column| {
        RunEntity::find()
            .select_only()
            .column(column)
            .filter(agent_run::Column::RepositoryId.eq(repository_id))
            .filter(column.is_not_null())
            .into_query()
    };
    let named = super::pull_request_ops::with_head_branch(
        db.get_database_backend(),
        repository_id,
        head_branch,
    )
    .filter(
        Condition::any()
            .add(
                pull_request::Column::Id
                    .in_subquery(named_by(agent_run::Column::ResultPullRequestId)),
            )
            .add(pull_request::Column::Id.in_subquery(named_by(agent_run::Column::PullRequestId))),
    )
    .count(db)
    .await
    .context("db: look up the agent runs' pull requests of a branch")?;
    Ok(named > 0)
}

/// Every ref prefix a run in `repository_id` was given to write under, once
/// each.
///
/// The CI gate asks it for a pull request that belongs to no run: one a person
/// opened from a branch the agent pushed to. A handful of rows — one per bot
/// for first runs, one per iterated pull request — however many runs there
/// were.
pub async fn write_ref_prefixes(
    db: &DatabaseConnection,
    repository_id: i64,
) -> Result<Vec<String>> {
    let mut query = RunEntity::find()
        .select_only()
        .column(agent_run::Column::WriteRefPrefix)
        .distinct()
        .filter(agent_run::Column::RepositoryId.eq(repository_id))
        .filter(agent_run::Column::WriteRefPrefix.is_not_null());
    // `Fix` and `fix` are two branches, and the gate has to hear of both.
    if db.get_database_backend() == DatabaseBackend::MySql {
        query = query.expr(exact::bytes(agent_run::Column::WriteRefPrefix.into_expr()));
    }
    let prefixes: Vec<Option<String>> = query
        .into_tuple()
        .all(db)
        .await
        .context("db: list the ref prefixes agent runs wrote under")?;
    Ok(prefixes.into_iter().flatten().collect())
}

/// Record that run `run_id` opened pull request `pr_id`. What it was about to ask it
/// does not ask any more, whatever becomes of the pull request.
///
/// Conditional on the run having opened none yet, so two pull requests racing
/// out of one run cannot both claim it, and on its not having ended with a
/// question, which a person may be answering; `false` means it has its result.
pub async fn record_opened_pull_request(
    db: &DatabaseConnection,
    run_id: i64,
    pr_id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("record what an agent run opened", || async move {
        let txn = db
            .begin()
            .await
            .context("db: begin recording what an agent run opened")?;
        let updated = RunEntity::update_many()
            .col_expr(
                agent_run::Column::ResultPullRequestId,
                sea_query::Expr::value(pr_id),
            )
            .filter(agent_run::Column::Id.eq(run_id))
            .filter(agent_run::Column::ResultPullRequestId.is_null())
            .filter(agent_run::Column::Status.ne("asked"))
            .exec(&txn)
            .await
            .context("db: record the pull request an agent run opened")?;
        if updated.rows_affected == 0 {
            // A retry of the same link is a success, even if the run has since ended.
            let recorded = lock_run(&txn, run_id)
                .await?
                .is_some_and(|run| run.result_pull_request_id == Some(pr_id));
            txn.rollback()
                .await
                .context("db: release the existing link")?;
            return Ok(recorded);
        }
        super::agent_run_question_ops::forget_unasked(&txn, run_id).await?;
        crate::commit_transaction(txn, "db: commit what an agent run opened").await?;
        Ok(true)
    })
    .await
}

/// Take one run of `bot_id`'s daily allowance for `day` (`YYYY-MM-DD`, UTC),
/// if fewer than `limit` are taken; `false` when the day is spent.
///
/// Run inside the transaction that records the run (card_b391e92474a0). The
/// decision is the conditional `UPDATE ... WHERE used < limit`, which every
/// backend evaluates against the row as the last committed writer left it,
/// so two assignments racing for the last run of the day take it once: the
/// loser waits on the winner's row lock and then finds `used = limit`. A
/// count of today's runs read first could be passed by both.
pub async fn reserve_daily_run(
    db: &impl ConnectionTrait,
    bot_id: i64,
    day: &str,
    limit: i64,
) -> Result<bool> {
    use crate::entities::agent_run_quota::{ActiveModel, Column, Entity};
    if limit <= 0 {
        return Ok(false);
    }
    let inserted = Entity::insert(ActiveModel {
        bot_id: Set(bot_id),
        day: Set(day.to_string()),
        used: Set(1),
        ..Default::default()
    })
    .on_conflict(
        sea_query::OnConflict::columns([Column::BotId, Column::Day])
            // MySQL has no `DO NOTHING`; a no-op update of the key is its
            // spelling, and it reports the row as not inserted all the same.
            .do_nothing_on([Column::Id])
            .to_owned(),
    )
    .try_insert()
    .exec(db)
    .await
    .context("db: open a bot's daily agent run allowance")?;
    match inserted {
        TryInsertResult::Inserted(_) => return Ok(true),
        TryInsertResult::Conflicted => {}
        TryInsertResult::Empty => {
            anyhow::bail!("db: a daily agent run allowance insert unexpectedly carried no values")
        }
    }
    let taken = Entity::update_many()
        .col_expr(Column::Used, sea_query::Expr::col(Column::Used).add(1_i64))
        .filter(Column::BotId.eq(bot_id))
        .filter(Column::Day.eq(day))
        .filter(Column::Used.lt(limit))
        .exec(db)
        .await
        .context("db: take a run of a bot's daily agent run allowance")?;
    Ok(taken.rows_affected == 1)
}

/// Point attempt `attempt_id` at the pipeline that carries it, if it points at
/// none yet and has not ended; `false` when another pipeline already does, or
/// when its run was cancelled before it got one.
///
/// Called in the transaction that writes the pipeline, so an attempt that has
/// a pipeline always says so, and a second enqueue of the same attempt (the
/// startup catch-up racing the request that started it) rolls its own
/// pipeline back instead of running the agent twice.
pub async fn link_attempt_pipeline(
    db: &impl ConnectionTrait,
    attempt_id: i64,
    pipeline_id: i64,
) -> Result<bool> {
    use crate::entities::agent_run_attempt::Column;
    let linked = AttemptEntity::update_many()
        .col_expr(Column::PipelineId, sea_query::Expr::value(pipeline_id))
        .filter(Column::Id.eq(attempt_id))
        .filter(Column::PipelineId.is_null())
        .filter(Column::FinishedAt.is_null())
        .exec(db)
        .await
        .context("db: point an agent run attempt at its pipeline")?;
    Ok(linked.rows_affected == 1)
}

/// End run `run_id` with `status`, if it is still active; `false` when it had
/// already ended.
///
/// The one transition into a terminal status: conditional on `active`, so of
/// two enders racing (a cancel and the job's own finish) exactly one sees
/// `true` and does what an ending does — and the other does nothing.
pub async fn finish_run(
    db: &impl ConnectionTrait,
    run_id: i64,
    status: &str,
    failure_reason: Option<&str>,
    finished_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let finished = RunEntity::update_many()
        .col_expr(agent_run::Column::Status, sea_query::Expr::value(status))
        .col_expr(
            agent_run::Column::Active,
            sea_query::Expr::value(Option::<bool>::None),
        )
        .col_expr(
            agent_run::Column::FailureReason,
            sea_query::Expr::value(failure_reason.map(str::to_string)),
        )
        .col_expr(
            agent_run::Column::FinishedAt,
            sea_query::Expr::value(finished_at),
        )
        .filter(agent_run::Column::Id.eq(run_id))
        .filter(agent_run::Column::Active.eq(true))
        .exec(db)
        .await
        .context("db: end an agent run")?;
    Ok(finished.rows_affected == 1)
}

/// The run whose attempt job `job_id` executes, if it is an agent run's.
pub async fn run_id_of_job(db: &impl ConnectionTrait, job_id: i64) -> Result<Option<i64>> {
    use crate::entities::agent_run_attempt::Column;
    AttemptEntity::find()
        .select_only()
        .column(Column::RunId)
        .filter(Column::PipelineId.in_subquery(super::pipeline_ops::pipeline_id_of_job(job_id)))
        .into_tuple()
        .one(db)
        .await
        .context("db: find the agent run of a job")
}

/// Lock run `run_id` until the end of the transaction `tx`, and read it as it
/// is then. Whatever else of the run the transaction locks comes after this:
/// the order is told at `lock_pipeline_for_transition` in `pipeline_ops`.
///
/// To be the transaction's first statement. SQLite ignores `FOR UPDATE`, and
/// there this writes, so that the transaction has the writer's slot before it
/// has read anything.
pub async fn lock_run(tx: &impl ConnectionTrait, run_id: i64) -> Result<Option<AgentRun>> {
    if tx.get_database_backend() == DbBackend::Sqlite {
        RunEntity::update_many()
            .filter(agent_run::Column::Id.eq(run_id))
            .col_expr(
                agent_run::Column::Status,
                sea_query::Expr::col(agent_run::Column::Status),
            )
            .exec(tx)
            .await
            .context("db: take the writer's slot for an agent run")?;
    }
    RunEntity::find_by_id(run_id)
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock an agent run")
}

/// The attempts of run `run_id`, oldest first.
pub async fn attempts_of_run(
    db: &impl ConnectionTrait,
    run_id: i64,
) -> Result<Vec<crate::entities::agent_run_attempt::Model>> {
    use crate::entities::agent_run_attempt::Column;
    AttemptEntity::find()
        .filter(Column::RunId.eq(run_id))
        .order_by_asc(Column::Attempt)
        .all(db)
        .await
        .context("db: list the attempts of an agent run")
}

/// The attempts of run `run_id`, oldest first, read with `FOR UPDATE` so
/// MySQL/MariaDB REPEATABLE READ sees the latest `finished_at`. Call only after
/// [`lock_run`].
pub async fn attempts_of_run_locked(
    db: &impl ConnectionTrait,
    run_id: i64,
) -> Result<Vec<crate::entities::agent_run_attempt::Model>> {
    use crate::entities::agent_run_attempt::Column;
    AttemptEntity::find()
        .filter(Column::RunId.eq(run_id))
        .order_by_asc(Column::Attempt)
        .lock_exclusive()
        .all(db)
        .await
        .context("db: lock the attempts of an agent run")
}

/// The active runs of `bot_id`, in any repository.
pub async fn active_runs_of_bot(db: &impl ConnectionTrait, bot_id: i64) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(agent_run::Column::BotId.eq(bot_id))
        .filter(agent_run::Column::Active.eq(true))
        .all(db)
        .await
        .context("db: list the active agent runs of a bot")
}

/// The active runs working on issue `issue_id`.
pub async fn active_runs_of_issue(
    db: &impl ConnectionTrait,
    issue_id: i64,
) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(agent_run::Column::IssueId.eq(issue_id))
        .filter(agent_run::Column::Active.eq(true))
        .all(db)
        .await
        .context("db: list the active agent runs of an issue")
}

/// Every active run, for the startup catch-up.
pub async fn active_runs(db: &impl ConnectionTrait) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(agent_run::Column::Active.eq(true))
        .order_by_asc(agent_run::Column::Id)
        .all(db)
        .await
        .context("db: list the active agent runs")
}

/// The run whose attempt pipeline `pipeline_id` carries, with that attempt.
pub async fn attempt_of_pipeline(
    db: &impl ConnectionTrait,
    pipeline_id: i64,
) -> Result<Option<(AgentRun, crate::entities::agent_run_attempt::Model)>> {
    use crate::entities::agent_run_attempt::Column;
    let Some(attempt) = AttemptEntity::find()
        .filter(Column::PipelineId.eq(pipeline_id))
        .one(db)
        .await
        .context("db: find the agent run attempt of a pipeline")?
    else {
        return Ok(None);
    };
    let run = RunEntity::find_by_id(attempt.run_id)
        .one(db)
        .await
        .context("db: find the agent run of an attempt")?;
    Ok(run.map(|run| (run, attempt)))
}

/// The runs of issue `issue_id` — its first run and the iterations on the
/// pull request it led to — newest first.
pub async fn runs_of_issue(db: &impl ConnectionTrait, issue_id: i64) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(agent_run::Column::IssueId.eq(issue_id))
        .order_by_desc(agent_run::Column::Id)
        .all(db)
        .await
        .context("db: list the agent runs of an issue")
}

/// The last run of each bot on each of the issues `issue_ids`, rounds on a pull request
/// left out.
pub async fn last_runs_on_issues(
    db: &impl ConnectionTrait,
    issue_ids: &[i64],
) -> Result<Vec<AgentRun>> {
    if issue_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut last = sea_query::Query::select();
    last.expr(agent_run::Column::Id.max())
        .from(agent_run::Entity)
        .and_where(agent_run::Column::IssueId.is_in(issue_ids.iter().copied()))
        .and_where(agent_run::Column::PullRequestId.is_null())
        .group_by_col(agent_run::Column::IssueId)
        .group_by_col(agent_run::Column::BotId);
    RunEntity::find()
        .filter(agent_run::Column::Id.in_subquery(last))
        .all(db)
        .await
        .context("db: find the last agent runs on issues")
}

/// The pipeline of the last attempt of each of the runs `run_ids`, where it has one.
pub async fn last_pipelines_of_runs(
    db: &impl ConnectionTrait,
    run_ids: &[i64],
) -> Result<std::collections::HashMap<i64, i64>> {
    use crate::entities::agent_run_attempt::Column;
    if run_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let attempts: Vec<(i64, Option<i64>)> = AttemptEntity::find()
        .select_only()
        .column(Column::RunId)
        .column(Column::PipelineId)
        .filter(Column::RunId.is_in(run_ids.iter().copied()))
        .order_by_asc(Column::Attempt)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the pipelines of agent runs")?;
    let last: std::collections::HashMap<i64, Option<i64>> = attempts.into_iter().collect();
    Ok(last
        .into_iter()
        .filter_map(|(run_id, pipeline_id)| Some((run_id, pipeline_id?)))
        .collect())
}

/// The newest `limit` runs of `bot_id`, in any repository, newest first.
pub async fn recent_runs_of_bot(
    db: &impl ConnectionTrait,
    bot_id: i64,
    limit: u64,
) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(agent_run::Column::BotId.eq(bot_id))
        .order_by_desc(agent_run::Column::CreatedAt)
        .order_by_desc(agent_run::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .context("db: list the agent runs of a bot")
}

/// Every run that opened pull request `pr_id` or iterated on it, oldest
/// first.
pub async fn runs_on_pull_request(db: &impl ConnectionTrait, pr_id: i64) -> Result<Vec<AgentRun>> {
    RunEntity::find()
        .filter(
            Condition::any()
                .add(agent_run::Column::ResultPullRequestId.eq(pr_id))
                .add(agent_run::Column::PullRequestId.eq(pr_id)),
        )
        .order_by_asc(agent_run::Column::Id)
        .all(db)
        .await
        .context("db: list the agent runs of a pull request")
}
