//! card_730e41df3bda: a job is the runner's only if the runner is told so.
//!
//! The poll that hands a job out has a deadline, and its connection may close.
//! Either used to drop the claim where it stood. While its transaction was being
//! committed that was too late: the database went on, the job was `assigned`, and
//! the runner had been answered that there was none.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};

use super::runner_concurrency_group_tests::handed_out;
use super::runner_lost_job_tests::{seed, Seeded};
use crate::common::spawn_test_app_with_db;

/// How long [`SlowClaim`] holds a claim up: longer than any poll here waits.
const HELD_UP: Duration = Duration::from_secs(4);

/// The next claim of a job takes [`HELD_UP`] to be written.
///
/// On SQLite and PostgreSQL it is the commit that takes it, which goes on when
/// nobody waits for it any more. MySQL runs nothing of ours in a commit: there
/// the claim waits for the row of the job.
struct SlowClaim {
    begun: Arc<AtomicBool>,
    db: rg_db::DatabaseConnection,
}

impl SlowClaim {
    async fn of(db: &rg_db::DatabaseConnection, job_id: i64) -> Self {
        let begun = Arc::new(AtomicBool::new(false));
        match db.get_database_backend() {
            DbBackend::Sqlite => {
                let pool = db.get_sqlite_connection_pool();
                let mut connections = Vec::new();
                for _ in 0..pool.options().get_max_connections() {
                    connections.push(pool.acquire().await.unwrap());
                }
                for connection in &mut connections {
                    let changes_a_job = Arc::new(AtomicBool::new(false));
                    let mut handle = connection.lock_handle().await.unwrap();
                    let changed = changes_a_job.clone();
                    handle.set_update_hook(move |change| {
                        if change.table == "pipeline_jobs" {
                            changed.store(true, Ordering::SeqCst);
                        }
                    });
                    let begun = begun.clone();
                    handle.set_commit_hook(move || {
                        if changes_a_job.swap(false, Ordering::SeqCst)
                            && !begun.swap(true, Ordering::SeqCst)
                        {
                            std::thread::sleep(HELD_UP);
                        }
                        true
                    });
                }
            }
            DbBackend::Postgres => {
                for statement in [
                    format!(
                        "CREATE FUNCTION slow_claim_{job_id}() RETURNS trigger LANGUAGE plpgsql \
                         AS $$ BEGIN PERFORM pg_sleep({}); RETURN NULL; END $$",
                        HELD_UP.as_secs()
                    ),
                    format!(
                        "CREATE CONSTRAINT TRIGGER slow_claim_{job_id} AFTER UPDATE ON \
                         pipeline_jobs DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN \
                         (NEW.id = {job_id} AND NEW.attempt = 1 AND NEW.status = 'assigned') \
                         EXECUTE FUNCTION slow_claim_{job_id}()"
                    ),
                ] {
                    db.execute_unprepared(&statement).await.unwrap();
                }
            }
            DbBackend::MySql => {
                let holder = db.begin().await.unwrap();
                holder
                    .query_one(Statement::from_string(
                        DbBackend::MySql,
                        format!("SELECT id FROM pipeline_jobs WHERE id = {job_id} FOR UPDATE"),
                    ))
                    .await
                    .unwrap();
                let watched = db.clone();
                tokio::spawn(async move {
                    claim_begins(&watched).await;
                    tokio::time::sleep(HELD_UP).await;
                    holder.rollback().await.unwrap();
                });
            }
        }
        Self {
            begun,
            db: db.clone(),
        }
    }

    /// Wait until the claim stands where it is held up.
    async fn begins(&self) {
        if self.db.get_database_backend() != DbBackend::Sqlite {
            return claim_begins(&self.db).await;
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.begun.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "no job was claimed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Wait until a server database has a claim that is held up.
async fn claim_begins(db: &rg_db::DatabaseConnection) {
    let backend = db.get_database_backend();
    let held_up = if backend == DbBackend::Postgres {
        "SELECT 1 AS held FROM pg_stat_activity \
         WHERE wait_event = 'PgSleep' AND datname = current_database()"
    } else {
        "SELECT 1 AS held FROM information_schema.processlist \
         WHERE db = DATABASE() AND command = 'Execute' AND info LIKE 'UPDATE%pipeline_jobs%'"
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while db
        .query_one(Statement::from_string(backend, held_up))
        .await
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "no job was claimed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn state_of(db: &rg_db::DatabaseConnection, seeded: &Seeded) -> (String, Option<i64>, i64) {
    let job = seeded.job(db).await;
    (job.status, job.runner_id, job.attempt)
}

#[tokio::test]
async fn a_claim_that_has_begun_is_not_cut_short_by_the_deadline() {
    let (base, db) = spawn_test_app_with_db().await;
    the_deadline_passes_during_the_claim(&base, &db, "claim-deadline").await;
}

pub(crate) async fn the_deadline_passes_during_the_claim(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
) {
    let seeded = seed(base, db, name, "echo once").await;
    let _slow = SlowClaim::of(db, seeded.job_id).await;
    // A busy machine may not get as far as the claim in the time of one poll.
    // Then the job is still there for the next one.
    for _ in 0..15 {
        let asked = Instant::now();
        let handed = handed_out(seeded.poll_for(base, "none", 2).await);
        let state = state_of(db, &seeded).await;
        if handed.is_none() {
            assert_eq!(
                state,
                ("pending".to_string(), None, 0),
                "the runner was told that there is no job, and one is its own"
            );
            continue;
        }
        assert_eq!(handed, Some(seeded.job_id));
        assert_eq!(state, ("assigned".into(), Some(seeded.runner_id), 1));
        assert!(
            asked.elapsed() > Duration::from_secs(2),
            "the claim was over before the deadline"
        );
        return;
    }
    panic!("no poll got as far as the claim");
}

#[tokio::test]
async fn a_job_claimed_for_a_runner_that_left_goes_back_to_the_queue() {
    let (base, db) = spawn_test_app_with_db().await;
    the_runner_leaves_during_the_claim(&base, &db, "claim-left").await;
}

pub(crate) async fn the_runner_leaves_during_the_claim(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
) {
    let seeded = seed(base, db, name, "echo once").await;
    let slow = SlowClaim::of(db, seeded.job_id).await;
    tokio::select! {
        answer = seeded.poll(base, "none") => panic!("answered before it left: {answer:?}"),
        () = slow.begins() => {}
    }

    // The watchdog, which would do it in ten minutes, does not run here.
    let deadline = Instant::now() + Duration::from_secs(30);
    while state_of(db, &seeded).await != ("pending".to_string(), None, 1) {
        assert!(
            Instant::now() < deadline,
            "the job of a runner that left is not in the queue: {:?}",
            state_of(db, &seeded).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        handed_out(seeded.poll(base, "none").await),
        Some(seeded.job_id)
    );
    assert_eq!(
        state_of(db, &seeded).await,
        ("assigned".into(), Some(seeded.runner_id), 2)
    );
}
