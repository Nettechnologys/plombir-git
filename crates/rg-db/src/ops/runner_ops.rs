//! Database operations for runners.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::repository;
use crate::entities::runner::{ActiveModel, Column, Entity as RunnerEntity, Model as Runner};
use crate::ops::pipeline_ops::{self, EndedJob, RunnerGoes, RunnerJob};
use crate::token_digest;

/// Register a new runner.
///
/// Generates a token, stores only its SHA-256, and returns the row together
/// with the plaintext — which is the caller's one and only chance to see it.
///
/// Returning the pair rather than a model carrying the token is what makes the
/// hashing hard to undo by accident: there is no field left to read the secret
/// back out of, so a future handler that wants to show a runner's token has to
/// notice it cannot.
///
/// `by` as in [`super::administration_ops::begin_on_instance`].
#[allow(clippy::too_many_arguments)]
pub async fn register_runner(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    name: &str,
    labels: &str,
    version: Option<&str>,
    os: Option<&str>,
    arch: Option<&str>,
) -> Result<(Runner, String)> {
    // card_adbe712869d6 (sideways): the repository read below comes before the
    // first write, and on SQLite (no `FOR UPDATE`) a deferred transaction
    // shaped like that is refused with `SQLITE_BUSY_SNAPSHOT` as soon as any
    // other connection commits in between — `busy_timeout` does not apply, and
    // a registration answered 500. The write-first remedy is not available
    // here: every `UPDATE` of `repositories` fires its search-index triggers.
    // So the whole transaction is re-run from a fresh snapshot instead, on the
    // request-write time budget: SQLite refuses the upgrade at once for as
    // long as the other writer holds the lock, so an attempt count would be
    // spent before a writer of any length let go. The token is drawn per
    // attempt, and only the committed one is returned.
    crate::contention::retry_transaction("register a runner", || {
        register_runner_once(db, by, repo_id, name, labels, version, os, arch)
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn register_runner_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    name: &str,
    labels: &str,
    version: Option<&str>,
    os: Option<&str>,
    arch: Option<&str>,
) -> Result<(Runner, String)> {
    let now = Utc::now();
    let token = generate_token();

    // The HTTP route resolves a live repository before it calls us, but that
    // read can race its soft-delete. Serialize issuance with retirement on the
    // repository row, so a credential cannot appear after the delete commits.
    let txn = super::administration_ops::begin_on_instance(db, by).await?;
    let live_repo = repository::Entity::find_by_id(repo_id)
        .filter(repository::Column::DeletedAt.is_null())
        .lock_exclusive()
        .one(&txn)
        .await
        .context("db: verify runner repository is live")?;
    anyhow::ensure!(live_repo.is_some(), "runner repository is not live");

    let active_model = ActiveModel {
        id: NotSet,
        repo_id: Set(Some(repo_id)),
        name: Set(name.to_string()),
        token_hash: Set(token_digest(&token)),
        status: Set("offline".to_string()),
        labels: Set(labels.to_string()),
        last_seen_at: Set(now),
        version: Set(version.map(|v| v.to_string())),
        os: Set(os.map(|v| v.to_string())),
        arch: Set(arch.map(|v| v.to_string())),
        created_at: Set(now),
        updated_at: Set(now),
    };

    let runner = active_model
        .insert(&txn)
        .await
        .context("db: register runner")?;
    record_credential(
        &txn,
        crate::notification::Event::RunnerTokenCreated,
        &runner.name,
    )
    .await?;

    txn.commit()
        .await
        .context("db: commit runner registration")?;

    Ok((runner, token))
}

/// Whether a heartbeat could be written now: an error says why not. It is one of
/// no runner, and changes nothing.
pub async fn take_a_write(db: &DatabaseConnection) -> Result<()> {
    RunnerEntity::update_many()
        .col_expr(Column::LastSeenAt, Expr::value(Utc::now()))
        .filter(Column::Id.eq(0))
        .exec(db)
        .await
        .context("db: write the heartbeat of no runner")?;
    Ok(())
}

/// When every runner was last heard of that is to say something now and then: one
/// that is not `offline`.
pub async fn last_words(db: &DatabaseConnection) -> Result<Vec<(i64, chrono::DateTime<Utc>)>> {
    RunnerEntity::find()
        .select_only()
        .column(Column::Id)
        .column(Column::LastSeenAt)
        .filter(Column::Status.is_in(["online", "busy"]))
        .into_tuple()
        .all(db)
        .await
        .context("db: read the last heartbeats of runners")
}

/// Update runner heartbeat and the liveness of its executing job atomically.
///
/// Runner authentication refreshes this on `/heartbeat`, which the external
/// runner calls every 30 seconds while a job is executing, and on any other
/// authenticated request once the stored value is 15 seconds old. The job
/// timestamp is part of the same fact: committing only the runner half would let
/// the job watchdog reclaim healthy work.
///
/// This is the heartbeat of a runner that does not say what it holds. It runs one
/// job at a time, so the job is the one it started last. An earlier one that is
/// still `running` has ended without this server hearing of it.
///
/// The jobs are written before the runner, by id: that is the order every
/// transaction that ends or takes back a runner's work locks them in (the order
/// is told at `lock_pipeline_for_transition` in `pipeline_ops`).
pub async fn update_heartbeat(db: &DatabaseConnection, runner_id: i64) -> Result<()> {
    // Read ahead of the transaction, whose first statement writes. A job
    // started or ended in between is one the next heartbeat finds, or none that
    // `touch_held_jobs` touches.
    let open = crate::ops::pipeline_ops::open_jobs_of_runner(db, runner_id, None).await?;
    let held = open
        .iter()
        .filter(|job| job.status == "running")
        .max_by_key(|job| (job.started_at, job.id))
        .map(|job| (job.id, None));
    update_heartbeat_of_held_jobs(db, runner_id, held.as_slice()).await
}

/// [`update_heartbeat`] for a runner that says which jobs it holds, as
/// `(id, attempt)`. Only those are kept alive: a job of a process that was
/// killed must not live on the heartbeat of the one that replaced it.
pub async fn update_heartbeat_of_held_jobs(
    db: &DatabaseConnection,
    runner_id: i64,
    held: &[(i64, Option<i64>)],
) -> Result<()> {
    crate::contention::retry_transaction("record a runner heartbeat", || {
        heartbeat_once(db, runner_id, held)
    })
    .await
}

async fn heartbeat_once(
    db: &DatabaseConnection,
    runner_id: i64,
    held: &[(i64, Option<i64>)],
) -> Result<()> {
    let now = Utc::now();
    let txn = db.begin().await.context("db: begin runner heartbeat")?;

    crate::ops::pipeline_ops::touch_held_jobs(&txn, runner_id, held).await?;
    RunnerEntity::update_many()
        .col_expr(Column::LastSeenAt, Expr::value(now))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(runner_id))
        .exec(&txn)
        .await
        .context("db: update runner heartbeat")?;

    txn.commit().await.context("db: commit runner heartbeat")?;
    Ok(())
}

/// Mark a runner that starts a job `busy`, in the transaction that starts it and
/// after the job's row is locked. Whether it is still there to start one: a runner
/// that was removed or stopped meanwhile stays so, and must not run the job.
pub(crate) async fn mark_starting_runner_busy(
    tx: &DatabaseTransaction,
    runner_id: i64,
) -> Result<bool> {
    let marked = RunnerEntity::update_many()
        .col_expr(Column::Status, Expr::value("busy".to_string()))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now().naive_utc()))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::Status.ne("offline"))
        .exec(tx)
        .await
        .context("db: mark a runner that starts a job busy")?;
    Ok(marked.rows_affected > 0)
}

/// Mark a runner that is polling for work `online`, when it was `offline`.
///
/// Only the job lifecycle used to move the status: `busy` when a job starts,
/// `online` when it finishes. A runner that registered — or came back after a
/// stop ([`stop_runner`]) — and found nothing to do was listed `offline` for
/// as long as it polled, which reads as "this machine is down" to the
/// administrator looking at it. A poll is the runner saying it is here.
/// `busy` is left alone: a poll does not finish the job it holds.
pub async fn mark_polling_runner_online(db: &DatabaseConnection, runner_id: i64) -> Result<()> {
    RunnerEntity::update_many()
        .col_expr(Column::Status, Expr::value("online".to_string()))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now().naive_utc()))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::Status.eq("offline"))
        .exec(db)
        .await
        .context("db: mark polling runner online")?;
    Ok(())
}

/// Lock the row of a runner that may be given a job: one that is there and was not
/// stopped. Whether it is.
pub(crate) async fn lock_live_runner(tx: &DatabaseTransaction, runner_id: i64) -> Result<bool> {
    let runner = RunnerEntity::find_by_id(runner_id)
        .filter(Column::Status.ne("offline"))
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock the runner a job is given to")?;
    Ok(runner.is_some())
}

/// Lock the row of a runner that is given up. Whether it has said nothing since
/// `last_word`.
pub(crate) async fn lock_silent_runner(
    tx: &DatabaseTransaction,
    runner_id: i64,
    last_word: chrono::DateTime<Utc>,
) -> Result<bool> {
    let runner = RunnerEntity::find_by_id(runner_id)
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock a silent runner")?;
    Ok(runner.is_some_and(|runner| runner.last_seen_at == last_word))
}

/// How the row of a runner goes.
#[derive(Clone, Copy)]
pub(crate) enum RowGoes {
    Offline,
    /// `Offline`, for one that has said nothing since this word of it.
    Silent(chrono::DateTime<Utc>),
    Deleted,
}

/// What became of the rows of runners that go.
#[must_use = "a transaction that found another job has to be rolled back"]
pub(crate) enum RowsGone {
    Gone,
    /// One of them has no row.
    NoSuchRunner,
    /// One of them took a job that `work` does not have.
    TookAnother,
    /// It has said something since, see [`RowGoes::Silent`].
    HeardOf,
}

/// Mark these runners `offline` or delete their rows, and look at their jobs once
/// more: the caller has settled `work`, and a runner may have taken another job
/// until this write. The transaction is one of [`begin_reading_committed`], run by
/// [`until_all_seen`].
///
/// Nothing else ends a runner: `runner_row_writer_guard` in `rg-http` looks for a
/// second place.
pub(crate) async fn runners_go(
    tx: &DatabaseTransaction,
    runners: &[i64],
    goes: RowGoes,
    work: &[RunnerJob],
) -> Result<RowsGone> {
    for &runner_id in runners {
        let rows = match goes {
            RowGoes::Offline | RowGoes::Silent(_) => {
                RunnerEntity::update_many()
                    .col_expr(Column::Status, Expr::value("offline".to_string()))
                    .col_expr(Column::UpdatedAt, Expr::value(Utc::now().naive_utc()))
                    .filter(Column::Id.eq(runner_id))
                    .exec(tx)
                    .await
                    .context("db: mark a runner offline")?
                    .rows_affected
            }
            RowGoes::Deleted => {
                RunnerEntity::delete_by_id(runner_id)
                    .exec(tx)
                    .await
                    .context("db: delete a runner")?
                    .rows_affected
            }
        };
        if rows == 0 {
            return Ok(RowsGone::NoSuchRunner);
        }
        // The row is locked now, so nothing more is said until this is over.
        if let RowGoes::Silent(last_word) = goes {
            let word: Option<chrono::DateTime<Utc>> = RunnerEntity::find_by_id(runner_id)
                .select_only()
                .column(Column::LastSeenAt)
                .into_tuple()
                .one(tx)
                .await
                .context("db: read the last heartbeat of a silent runner")?;
            if word != Some(last_word) {
                return Ok(RowsGone::HeardOf);
            }
        }
        if !pipeline_ops::took_no_more(tx, runner_id, work).await? {
            return Ok(RowsGone::TookAnother);
        }
    }
    Ok(RowsGone::Gone)
}

/// What came of one try to end a runner's part in its jobs.
pub(crate) enum Try<T> {
    Went(T),
    /// It took another job after its jobs were read, and nothing was written.
    TookAnother,
}

/// How many times the jobs of a runner that goes are read again because it took
/// another one meanwhile. A runner holds one job at a time, so the second time is
/// rare already.
const TRIES_TO_GO: usize = 10;

/// Run the transaction `once` until it has seen every job of the runner.
pub(crate) async fn until_all_seen<T, F, Fut>(what: &str, mut once: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Try<T>>>,
{
    for _ in 0..TRIES_TO_GO {
        if let Try::Went(outcome) = crate::contention::retry_transaction(what, &mut once).await? {
            return Ok(outcome);
        }
    }
    anyhow::bail!("db: {what}: the runner took another job each of {TRIES_TO_GO} times")
}

/// A transaction whose every read sees what is committed by then: the last look
/// at a runner's jobs comes after waiting for its row, and an older snapshot,
/// which MySQL reads from by default, would not show the job it waited for.
pub(crate) async fn begin_reading_committed(
    db: &DatabaseConnection,
) -> Result<DatabaseTransaction> {
    let isolation = match db.get_database_backend() {
        DatabaseBackend::Sqlite => None,
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Some(IsolationLevel::ReadCommitted),
    };
    db.begin_with_config(isolation, None)
        .await
        .context("db: begin the end of a runner's work")
}

/// Mark a runner whose last running job was ended without it, or which asks for
/// work without it, `online` again: no finish of that job will.
pub async fn mark_busy_runner_online(db: &impl ConnectionTrait, runner_id: i64) -> Result<()> {
    RunnerEntity::update_many()
        .col_expr(Column::Status, Expr::value("online".to_string()))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now().naive_utc()))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::Status.eq("busy"))
        .exec(db)
        .await
        .context("db: mark a runner without a job online")?;
    Ok(())
}

/// Retire a runner the watchdog found unreachable: hand back the jobs it never
/// started and mark it `offline`, both or neither. The ones it did start are
/// not handed back, as they may still be running there: the watchdog ends them
/// first ([`fail_job_of_silent_runner`](crate::ops::pipeline_ops::fail_job_of_silent_runner)).
///
/// The two writes are only correct together, and the watchdog used to make them
/// separately, in the order that disarms its own retry: `status = 'offline'`
/// first, then the job reset. [`last_words`] selects on
/// `status IN ('online', 'busy')`, so a reset that failed after the status
/// landed left jobs pinned to a runner that branch would never look at again —
/// the loop had written the row out of its own selection (card_4d1d8b9fba56).
///
/// One transaction rather than a reordering, mirroring [`deregister_runner`]:
/// the pair is the same pair, and the failure of either write must leave the
/// runner in a status the next tick still selects, sixty seconds later.
///
/// `last_word` is the `last_seen_at` the watchdog judged it by. Returns how many
/// jobs were handed back to the queue, or `None`, with nothing written, when the
/// runner has said something since or is not there any more.
pub async fn retire_unreachable_runner(
    db: &DatabaseConnection,
    runner_id: i64,
    last_word: chrono::DateTime<Utc>,
) -> Result<Option<u64>> {
    until_all_seen("retire an unreachable runner", || {
        retire_once(db, runner_id, last_word)
    })
    .await
}

async fn retire_once(
    db: &DatabaseConnection,
    runner_id: i64,
    last_word: chrono::DateTime<Utc>,
) -> Result<Try<Option<u64>>> {
    let work = pipeline_ops::work_of_runners(db, &[runner_id]).await?;
    let txn = begin_reading_committed(db).await?;

    let released = pipeline_ops::release_unreachable_runner_jobs(&txn, &work).await?;
    match runners_go(&txn, &[runner_id], RowGoes::Silent(last_word), &work).await? {
        RowsGone::Gone => {}
        // One that was removed meanwhile left no job behind.
        RowsGone::NoSuchRunner | RowsGone::HeardOf => {
            txn.rollback()
                .await
                .context("db: roll back offline runner retirement")?;
            return Ok(Try::Went(None));
        }
        RowsGone::TookAnother => return try_again(txn).await,
    }

    txn.commit()
        .await
        .context("db: commit offline runner retirement")?;
    Ok(Try::Went(Some(released)))
}

/// Undo a try that found a job it had not read.
pub(crate) async fn try_again<T>(txn: DatabaseTransaction) -> Result<Try<T>> {
    txn.rollback()
        .await
        .context("db: roll back the end of a runner that took another job")?;
    Ok(Try::TookAnother)
}

/// Take a runner that is stopping on purpose, and does not say which jobs it
/// holds, out of rotation without forgetting it: hand the jobs it never started
/// back to the queue, end the ones it did
/// ([`take_back_runner_jobs`](crate::ops::pipeline_ops::take_back_runner_jobs)),
/// and mark it `offline`, all or nothing.
///
/// This is what `POST /runners/{id}/deregister` does, and deliberately *not*
/// what [`deregister_runner`] does. A runner calls that route on every
/// `SIGTERM` — a unit restart, a host reboot, a container image bump — and
/// comes back minutes later reading the same token from its config. Deleting
/// the row took the token hash with it, so the restarted process was answered
/// `401` on every poll until somebody re-registered it with an administrator's
/// password (card_ffdc32984243). GitHub's self-hosted runner and `act_runner`
/// keep their registration across a stop for the same reason; only an explicit
/// removal — here `DELETE /admin/runners/{id}` — revokes it.
///
/// Returns the jobs that ended, or `None` when no runner row matched, and then
/// nothing is written about its jobs either.
pub async fn stop_runner(db: &DatabaseConnection, runner_id: i64) -> Result<Option<Vec<EndedJob>>> {
    until_all_seen("stop a runner", || stop_once(db, runner_id, None)).await
}

/// [`stop_runner`] for a runner that says which jobs it holds, as
/// `(id, attempt)`: those go back to the queue, with the ones it never started,
/// and none ends ([`hand_back_held_jobs`](crate::ops::pipeline_ops::hand_back_held_jobs)).
/// Whether there was such a runner.
pub async fn stop_runner_holding(
    db: &DatabaseConnection,
    runner_id: i64,
    held: &[(i64, Option<i64>)],
) -> Result<bool> {
    let stopped = until_all_seen("stop a runner", || stop_once(db, runner_id, Some(held))).await?;
    Ok(stopped.is_some())
}

async fn stop_once(
    db: &DatabaseConnection,
    runner_id: i64,
    held: Option<&[(i64, Option<i64>)]>,
) -> Result<Try<Option<Vec<EndedJob>>>> {
    let work = pipeline_ops::work_of_runners(db, &[runner_id]).await?;
    let txn = begin_reading_committed(db).await?;

    let ended = match held {
        Some(held) => {
            pipeline_ops::hand_back_held_jobs(&txn, &work, held).await?;
            Vec::new()
        }
        None => pipeline_ops::take_back_runner_jobs(&txn, &work, RunnerGoes::Stopped).await?,
    };

    match runners_go(&txn, &[runner_id], RowGoes::Offline, &work).await? {
        RowsGone::Gone => {}
        RowsGone::NoSuchRunner => {
            txn.rollback().await.context("db: rollback runner stop")?;
            return Ok(Try::Went(None));
        }
        RowsGone::TookAnother | RowsGone::HeardOf => return try_again(txn).await,
    }

    txn.commit().await.context("db: commit runner stop")?;
    Ok(Try::Went(Some(ended)))
}

/// Find a runner by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Runner>> {
    RunnerEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find runner by id")
}

/// Find a runner by the token it presented.
///
/// The argument is the plaintext bearer token off the wire; the stored column
/// holds only its hash, so the comparison happens between hashes.
pub async fn find_by_token(db: &DatabaseConnection, token: &str) -> Result<Option<Runner>> {
    RunnerEntity::find()
        .filter(Column::TokenHash.eq(token_digest(token)))
        .one(db)
        .await
        .context("db: find runner by token")
}

/// List all runners (for admin).
pub async fn list_all(db: &DatabaseConnection) -> Result<Vec<Runner>> {
    RunnerEntity::find()
        .order_by_desc(Column::LastSeenAt)
        .all(db)
        .await
        .context("db: list all runners")
}

/// The runners registered for one repository, most recently seen first.
///
/// A runner serves exactly the repository it was registered for (`repo_id`);
/// a row without one polls nothing until it is re-registered, so it serves no
/// repository and is not listed under any.
pub async fn list_for_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<Runner>> {
    RunnerEntity::find()
        .filter(Column::RepoId.eq(repo_id))
        .order_by_desc(Column::LastSeenAt)
        .order_by_asc(Column::Id)
        .all(db)
        .await
        .context("db: list repository runners")
}

/// Deregister a runner: hand the jobs it never started back to the queue, end
/// the ones it did ([`take_back_runner_jobs`](crate::ops::pipeline_ops::take_back_runner_jobs)),
/// and delete the runner row, as one transaction.
///
/// The writes are not independent. `pipeline_jobs.runner_id` points at the row
/// being deleted, so committing the delete alone strands every
/// `assigned`/`running` job on a runner that no longer exists — the scheduler
/// hands those jobs to nobody, and only the watchdog's stuck-job sweep
/// eventually notices. Settling the jobs alone ends the work of a runner that is
/// still there. Inside one transaction there is no half: either the jobs are
/// settled and the runner is gone, or nothing changed and the error says so.
///
/// Returns the jobs that ended, or `None` when no runner row matched — the
/// caller's 404 — and then nothing is written about its jobs either.
///
/// `by` as in [`super::administration_ops::begin_on_instance`].
pub async fn deregister_runner(
    db: &DatabaseConnection,
    by: Option<i64>,
    runner_id: i64,
) -> Result<Option<Vec<EndedJob>>> {
    until_all_seen("deregister a runner", || {
        deregister_runner_once(db, by, runner_id)
    })
    .await
}

async fn deregister_runner_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    runner_id: i64,
) -> Result<Try<Option<Vec<EndedJob>>>> {
    let work = pipeline_ops::work_of_runners(db, &[runner_id]).await?;
    let txn = begin_reading_committed(db).await?;
    if let Err(refusal) = super::administration_ops::require_instance_administrator(&txn, by).await
    {
        txn.rollback().await.context("db: rollback transaction")?;
        return Err(refusal);
    }

    let ended = pipeline_ops::take_back_runner_jobs(&txn, &work, RunnerGoes::Removed).await?;
    let before = RunnerEntity::find_by_id(runner_id).one(&txn).await?;

    match runners_go(&txn, &[runner_id], RowGoes::Deleted, &work).await? {
        RowsGone::Gone => {}
        RowsGone::NoSuchRunner => {
            txn.rollback().await.context("db: rollback transaction")?;
            return Ok(Try::Went(None));
        }
        RowsGone::TookAnother | RowsGone::HeardOf => return try_again(txn).await,
    }
    if let Some(before) = before {
        record_credential(
            &txn,
            crate::notification::Event::RunnerTokenRevoked,
            &before.name,
        )
        .await?;
    }

    txn.commit().await.context("db: commit transaction")?;
    Ok(Try::Went(Some(ended)))
}

async fn record_credential(
    db: &impl ConnectionTrait,
    event: crate::notification::Event,
    name: &str,
) -> Result<()> {
    if let Some(actor) = crate::notification::current_actor_id() {
        let mut event =
            super::notification_delivery_ops::QueueEvent::security(actor, event, Some(name.into()));
        // Instance-level issuance: do not include a private repository title
        // or fan out to its owner. Dispatcher rechecks administrator status.
        event.admin_only = true;
        super::notification_delivery_ops::enqueue(db, &event).await?;
    }
    Ok(())
}

/// Generate a unique token for runner authentication.
fn generate_token() -> String {
    // Use UUID v4 to generate a unique token (36 chars with hyphens)
    // Remove hyphens to get 32-char token
    uuid::Uuid::new_v4().to_string().replace('-', "")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `register_runner` mints and `find_by_token` — what `authenticate_runner`
    /// asks for every runner request — verifies. Each hashes on its own side,
    /// so this is where a change to one of them has to show (card_1274e045904e).
    #[tokio::test]
    async fn a_registered_runner_token_is_the_one_its_lookup_accepts() {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("in-memory database");
        crate::run_migrations(&db).await.expect("migrations");
        let user =
            crate::ops::user_ops::create_user(&db, "runner-owner", "ro@example.test", "", "")
                .await
                .expect("owner");
        let now = Utc::now();
        let repo = crate::ops::repo_ops::create(
            &db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("runner-repo".to_string()),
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
        .expect("repository");

        let (runner, token) = register_runner(
            &db,
            None,
            repo.id,
            "issued",
            r#"["linux"]"#,
            None,
            None,
            None,
        )
        .await
        .expect("register");
        let found = find_by_token(&db, &token)
            .await
            .expect("lookup")
            .expect("the issued token authenticates");
        assert_eq!(found.id, runner.id);

        let mut altered = token.clone();
        let last = altered.pop().expect("a non-empty token");
        altered.push(if last == '0' { '1' } else { '0' });
        assert!(find_by_token(&db, &altered)
            .await
            .expect("lookup")
            .is_none());
    }

    /// The floor this whole change rests on: the token is a v4 UUID's 122 bits
    /// of CSPRNG output, so the unsalted hash has nothing to attack. If the
    /// generator is ever weakened to something guessable, that is the moment
    /// the storage scheme stops being sound — so the format is pinned here.
    #[test]
    fn a_generated_token_is_32_hex_characters_and_never_repeats() {
        let a = generate_token();
        let b = generate_token();

        assert_eq!(a.len(), 32, "token: {a}");
        assert!(
            a.chars().all(|c| c.is_ascii_hexdigit()),
            "token is not hex: {a}"
        );
        assert_ne!(a, b, "two registrations produced the same token");
    }

    #[test]
    fn hashing_is_deterministic_and_hides_the_token() {
        let token = generate_token();
        let hash = token_digest(&token);

        assert_eq!(hash, token_digest(&token));
        assert_ne!(hash, token);
        assert_eq!(hash.len(), 64, "expected SHA-256 hex, got {hash}");
        assert_ne!(hash, token_digest(&generate_token()));
    }
}
