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
use crate::common::{set_runner_status, spawn_test_app_with_db};

/// How long [`SlowClaim`] holds a claim up: longer than any poll here waits.
const HELD_UP: Duration = Duration::from_secs(4);

/// The next claim of a job takes [`HELD_UP`] to be written.
///
/// On SQLite and PostgreSQL it is the commit that takes it, which goes on when
/// nobody waits for it any more. MySQL runs nothing of ours in a commit: there
/// the claim waits for the row of the job.
pub(crate) struct SlowClaim {
    begun: Arc<AtomicBool>,
    db: rg_db::DatabaseConnection,
}

impl SlowClaim {
    pub(crate) async fn of(db: &rg_db::DatabaseConnection, job_id: i64) -> Self {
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
                    .query_one_raw(Statement::from_string(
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
            _ => unreachable!("no other database is supported"),
        }
        Self {
            begun,
            db: db.clone(),
        }
    }

    /// Wait until the claim stands where it is held up.
    pub(crate) async fn begins(&self) {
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
        .query_one_raw(Statement::from_string(backend, held_up))
        .await
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "no job was claimed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Holds the row of a job, and has written another attempt into it: another runner
/// was given the job and it came back, both since the poll that is to begin now has
/// read it.
struct GivenAndBack {
    holder: sea_orm::DatabaseTransaction,
    db: rg_db::DatabaseConnection,
}

impl GivenAndBack {
    async fn of(db: &rg_db::DatabaseConnection, seeded: &Seeded) -> Self {
        // The poll has nothing to write before its claim.
        set_runner_status(db, seeded.runner_id, "online")
            .await
            .unwrap();
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared(&format!(
                "UPDATE pipeline_jobs SET attempt = attempt + 1 WHERE id = {}",
                seeded.job_id
            ))
            .await
            .unwrap();
        Self {
            holder,
            db: db.clone(),
        }
    }

    /// Wait until a claim waits for the row.
    async fn claim_waits(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let backend = self.db.get_database_backend();
        let mut waits = 0;
        // SQLite and MySQL do not say who waits. The claim keeps its connection or
        // its statement all the while, which a query of the poll does not.
        let long_enough = if backend == DbBackend::Postgres {
            1
        } else {
            50
        };
        while waits < long_enough {
            assert!(Instant::now() < deadline, "no claim waits for the job");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let waiting = match backend {
                DbBackend::Sqlite => self.db.get_sqlite_connection_pool().num_idle() == 0,
                DbBackend::Postgres => {
                    self.is_there(
                        "SELECT 1 AS held FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                         AND datname = current_database() AND query LIKE '%pipeline_jobs%'",
                    )
                    .await
                }
                DbBackend::MySql => {
                    self.is_there(
                        "SELECT 1 AS held FROM information_schema.processlist WHERE \
                         db = DATABASE() AND command = 'Execute' AND \
                         id <> CONNECTION_ID() AND info LIKE '%pipeline_jobs%'",
                    )
                    .await
                }
                _ => unreachable!("no other database is supported"),
            };
            waits = if waiting { waits + 1 } else { 0 };
        }
    }

    /// Let the claim go on, and see the other attempt.
    async fn seen(self) {
        self.holder.commit().await.unwrap();
    }

    /// Not asked by the holder: PostgreSQL shows a transaction the same activity
    /// again and again.
    async fn is_there(&self, query: &str) -> bool {
        let row = Statement::from_string(self.db.get_database_backend(), query);
        self.db.query_one_raw(row).await.unwrap().is_some()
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

/// card_c4641a4caf48: the attempt the runner is told is the one it was given, and so
/// the one its reports are taken for.
#[tokio::test]
async fn a_runner_is_told_the_attempt_it_was_given() {
    let (base, db) = spawn_test_app_with_db().await;
    the_job_was_given_and_came_back_before_the_claim(&base, &db, "claim-attempt").await;
}

pub(crate) async fn the_job_was_given_and_came_back_before_the_claim(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
) {
    let seeded = seed(base, db, name, "echo once").await;
    let given_and_back = GivenAndBack::of(db, &seeded).await;
    let (polled, ()) = tokio::join!(seeded.poll(base, "none"), async {
        given_and_back.claim_waits().await;
        given_and_back.seen().await;
    });
    let told = polled.expect("the job is there")["attempt"]
        .as_i64()
        .expect("the attempt");
    assert_eq!(
        (told, state_of(db, &seeded).await),
        (2, ("assigned".into(), Some(seeded.runner_id), 2))
    );
    for (report, body) in [
        ("start", serde_json::json!({})),
        (
            "finish",
            serde_json::json!({ "status": "success", "exit_code": 0 }),
        ),
    ] {
        let answer = seeded.report(base, report, told, body).await;
        assert_eq!(answer, reqwest::StatusCode::OK, "{report}");
    }
}

/// The same job, and the runner is gone by the time of the claim. What is put back is
/// the attempt that was claimed, so a claim of another one would keep the job from
/// everybody until the watchdog comes.
#[tokio::test]
async fn a_job_that_came_back_is_not_kept_for_a_runner_that_left() {
    let (base, db) = spawn_test_app_with_db().await;
    the_job_came_back_and_the_runner_left(&base, &db, "claim-attempt-left").await;
}

pub(crate) async fn the_job_came_back_and_the_runner_left(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
) {
    let seeded = seed(base, db, name, "echo once").await;
    let given_and_back = GivenAndBack::of(db, &seeded).await;
    tokio::select! {
        answer = seeded.poll(base, "none") => panic!("answered before it left: {answer:?}"),
        () = given_and_back.claim_waits() => {}
    }
    // The server is to know that the connection is gone.
    tokio::time::sleep(Duration::from_secs(1)).await;
    given_and_back.seen().await;
    // Another poll might come before the claim that waits here.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        state_of(db, &seeded).await,
        ("pending".into(), None, 1),
        "the job is kept for a runner that left"
    );
    assert_eq!(
        handed_out(seeded.poll(base, "none").await),
        Some(seeded.job_id)
    );
}
