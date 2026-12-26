//! Database operations for runners.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::repository;
use crate::entities::runner::{ActiveModel, Column, Entity as RunnerEntity, Model as Runner};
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
pub async fn register_runner(
    db: &DatabaseConnection,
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
        register_runner_once(db, repo_id, name, labels, version, os, arch)
    })
    .await
}

async fn register_runner_once(
    db: &DatabaseConnection,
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
    let txn = db.begin().await.context("db: begin runner registration")?;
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

/// Update runner heartbeat and the liveness of its executing job atomically.
///
/// Runner authentication refreshes this on `/heartbeat`, which the external
/// runner calls every 30 seconds while a job is executing, and on any other
/// authenticated request once the stored value is 15 seconds old. The job timestamp is part of the same fact: committing only the
/// runner half would let the job watchdog reclaim healthy work.
///
/// The jobs are written before the runner, by id: that is the order every
/// transaction that ends or takes back a runner's work locks them in (the order
/// is told at `lock_pipeline_for_transition` in `pipeline_ops`).
pub async fn update_heartbeat(db: &DatabaseConnection, runner_id: i64) -> Result<()> {
    // Read ahead of the transaction, whose first statement writes. A job
    // started or ended in between is one the next heartbeat finds, or none that
    // `touch_held_jobs` touches.
    let running = crate::ops::pipeline_ops::open_jobs_of_runner(db, runner_id, None).await?;
    let held = running.iter().map(|job| (job.id, None)).collect::<Vec<_>>();
    update_heartbeat_of_held_jobs(db, runner_id, &held).await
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

/// Update runner status.
pub async fn update_status(db: &impl ConnectionTrait, runner_id: i64, status: &str) -> Result<()> {
    let now = Utc::now().naive_utc();

    RunnerEntity::update_many()
        .col_expr(Column::Status, Expr::value(status.to_string()))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(runner_id))
        .exec(db)
        .await
        .context("db: update runner status")?;

    Ok(())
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

/// Mark a runner whose last running job was ended without it `online` again: no
/// finish of that job will.
pub(crate) async fn mark_busy_runner_online(
    db: &impl ConnectionTrait,
    runner_id: i64,
) -> Result<()> {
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
/// first ([`fail_lost_job`](crate::ops::pipeline_ops::fail_lost_job)).
///
/// The two writes are only correct together, and the watchdog used to make them
/// separately, in the order that disarms its own retry: `status = 'offline'`
/// first, then the job reset. `find_offline_runners` selects on
/// `status IN ('online', 'busy')`, so a reset that failed after the status
/// landed left jobs pinned to a runner that branch would never look at again —
/// the loop had written the row out of its own selection (card_4d1d8b9fba56).
///
/// One transaction rather than a reordering, mirroring [`deregister_runner`]:
/// the pair is the same pair, and the failure of either write must leave the
/// runner in a status the next tick still selects, sixty seconds later.
///
/// Returns how many jobs were handed back to the queue.
pub async fn retire_unreachable_runner(db: &DatabaseConnection, runner_id: i64) -> Result<u64> {
    crate::contention::retry_transaction("retire an unreachable runner", || {
        retire_once(db, runner_id)
    })
    .await
}

async fn retire_once(db: &DatabaseConnection, runner_id: i64) -> Result<u64> {
    let txn = db
        .begin()
        .await
        .context("db: begin offline runner retirement")?;

    let released =
        crate::ops::pipeline_ops::release_unreachable_runner_jobs(&txn, runner_id).await?;
    update_status(&txn, runner_id, "offline").await?;

    txn.commit()
        .await
        .context("db: commit offline runner retirement")?;
    Ok(released)
}

/// Take a runner that is stopping on purpose out of rotation without
/// forgetting it: hand its in-flight jobs back to the pool and mark it
/// `offline`, both or neither.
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
/// Returns `false` when no runner row matched, and rolls the reset back rather
/// than leaving jobs reset in the name of a runner that was not there.
pub async fn stop_runner(db: &DatabaseConnection, runner_id: i64) -> Result<bool> {
    crate::contention::retry_transaction("stop a runner", || stop_once(db, runner_id, None)).await
}

/// [`stop_runner`] for a runner that says which jobs it holds, as
/// `(id, attempt)`: only those go back to the pool, with the ones it never
/// started ([`hand_back_held_jobs`](crate::ops::pipeline_ops::hand_back_held_jobs)).
pub async fn stop_runner_holding(
    db: &DatabaseConnection,
    runner_id: i64,
    held: &[(i64, Option<i64>)],
) -> Result<bool> {
    crate::contention::retry_transaction("stop a runner", || stop_once(db, runner_id, Some(held)))
        .await
}

async fn stop_once(
    db: &DatabaseConnection,
    runner_id: i64,
    held: Option<&[(i64, Option<i64>)]>,
) -> Result<bool> {
    let txn = db.begin().await.context("db: begin runner stop")?;

    match held {
        Some(held) => {
            crate::ops::pipeline_ops::hand_back_held_jobs(&txn, runner_id, held).await?;
        }
        None => {
            crate::ops::pipeline_ops::reset_runner_jobs(&txn, runner_id).await?;
        }
    }

    let stopped = RunnerEntity::update_many()
        .col_expr(Column::Status, Expr::value("offline".to_string()))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now().naive_utc()))
        .filter(Column::Id.eq(runner_id))
        .exec(&txn)
        .await
        .context("db: mark stopping runner offline")?
        .rows_affected
        > 0;

    if !stopped {
        txn.rollback().await.context("db: rollback runner stop")?;
        return Ok(false);
    }

    txn.commit().await.context("db: commit runner stop")?;
    Ok(true)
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

/// Deregister a runner: hand its in-flight jobs back to the pool and delete the
/// runner row, as one transaction.
///
/// The two writes are not independent. `pipeline_jobs.runner_id` points at the
/// row being deleted, so committing the delete without the reset strands every
/// `assigned`/`running` job on a runner that no longer exists — the scheduler
/// hands those jobs to nobody, and only the watchdog's stuck-job sweep
/// eventually notices. Committing the reset without the delete is the harmless
/// half, but a caller that did the two separately had no way to tell which half
/// it got. Inside one transaction there is no half: either the pool got the
/// jobs back and the runner is gone, or nothing changed and the error says so.
///
/// Returns `false` when no runner row matched — the caller's 404 — and rolls
/// the reset back rather than leaving jobs reset in the name of a runner that
/// was not there to deregister.
///
/// The jobs are read before anything is written, a shape SQLite refuses while
/// anyone else writes (see `crate::contention`), so the transaction is re-run.
pub async fn deregister_runner(db: &DatabaseConnection, runner_id: i64) -> Result<bool> {
    crate::contention::retry_transaction("deregister a runner", || {
        deregister_runner_once(db, runner_id)
    })
    .await
}

async fn deregister_runner_once(db: &DatabaseConnection, runner_id: i64) -> Result<bool> {
    let txn = db.begin().await.context("db: begin transaction")?;

    crate::ops::pipeline_ops::reset_runner_jobs(&txn, runner_id).await?;
    let before = RunnerEntity::find_by_id(runner_id).one(&txn).await?;

    let deleted = RunnerEntity::delete_by_id(runner_id)
        .exec(&txn)
        .await
        .context("db: delete runner")?
        .rows_affected
        > 0;

    if !deleted {
        txn.rollback().await.context("db: rollback transaction")?;
        return Ok(false);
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
    Ok(true)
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

        let (runner, token) =
            register_runner(&db, repo.id, "issued", r#"["linux"]"#, None, None, None)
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
