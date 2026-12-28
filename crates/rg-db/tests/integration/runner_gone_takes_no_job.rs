//! W14H-R1, R3: a runner that was removed or stopped, or went with its repository,
//! takes no job any more, and what it took just before goes back to the queue.
//!
//! A runner asks for work in a request that stays open, and the claim that
//! answers it looked at the job alone. So one that was removed meanwhile was
//! handed the next job with the repository's secrets, and the job stayed
//! `assigned` to a runner that no longer existed. The removal, in turn, settled
//! the jobs it had read before it began and saw none that was taken since.
//!
//! Who comes first is the database's to say, so each of these is a claim about
//! every one of them: `PLOMBIR_GIT_TEST_DATABASE_URL` points the file at
//! PostgreSQL or MySQL.

use std::sync::Arc;
use std::time::Duration;

use rg_db::entities::{pipeline_job, repository, runner};
use rg_db::ops::{pipeline_ops, repo_ops, runner_ops};
use rg_db::sea_orm::{
    sea_query::Expr,
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QueryFilter,
    QuerySelect, TransactionTrait,
};
use tokio::sync::Notify;

async fn setup() -> (DatabaseConnection, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("a directory for the database");
    let url = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => url,
        _ => format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("runner.db").display()
        ),
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, temp)
}

/// How a runner goes.
#[derive(Clone, Copy, Debug)]
enum Goes {
    Removed,
    Stopped,
    /// Nothing was heard of it for too long.
    Silent,
    WithItsRepository,
}

const EACH: [Goes; 4] = [
    Goes::Removed,
    Goes::Stopped,
    Goes::Silent,
    Goes::WithItsRepository,
];

impl Goes {
    async fn go(self, db: &DatabaseConnection, runner_id: i64, repo_id: i64) {
        match self {
            Self::Silent => {
                let runner = runner_ops::find_by_id(db, runner_id)
                    .await
                    .expect("read the runner")
                    .expect("the runner is there");
                runner_ops::retire_unreachable_runner(db, runner_id, runner.last_seen_at)
                    .await
                    .expect("retire the runner")
                    .expect("nothing was heard of the runner");
            }
            Self::WithItsRepository => {
                let stale_before = chrono::Utc::now() - chrono::Duration::hours(1);
                assert_eq!(
                    repo_ops::soft_delete_unless_mirror_syncing(db, repo_id, stale_before)
                        .await
                        .expect("delete the repository"),
                    repo_ops::RepositoryRetirement::Deleted
                );
            }
            Self::Removed => {
                runner_ops::deregister_runner(db, None, runner_id)
                    .await
                    .expect("remove the runner");
            }
            Self::Stopped => {
                runner_ops::stop_runner_holding(db, runner_id, &[])
                    .await
                    .expect("stop the runner");
            }
        }
    }
}

/// A runner that asks for work.
struct Asking {
    db: DatabaseConnection,
    runner_id: i64,
    repo_id: i64,
}

impl Asking {
    async fn new(db: &DatabaseConnection) -> Self {
        let name = format!("gone-{}", uuid::Uuid::new_v4().simple());
        let user = rg_db::ops::user_ops::create_user(
            db,
            &name,
            &format!("{name}@example.invalid"),
            "",
            "Owner",
        )
        .await
        .expect("create fixture user");
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set(name.clone()),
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
        .expect("create fixture repository");
        let (runner, _) =
            runner_ops::register_runner(db, None, repo.id, &name, "[]", None, None, None)
                .await
                .expect("register fixture runner");
        runner_ops::mark_polling_runner_online(db, runner.id)
            .await
            .expect("the runner asks for work");
        Self {
            db: db.clone(),
            runner_id: runner.id,
            repo_id: repo.id,
        }
    }

    async fn pending_job(&self) -> i64 {
        let pipeline = pipeline_ops::create_pipeline(
            &self.db,
            self.repo_id,
            "3333333333333333333333333333333333333333",
            "refs/heads/main",
            "push",
            None,
        )
        .await
        .expect("create fixture pipeline");
        let stage = pipeline_ops::create_stage(&self.db, pipeline.id, "deploy", 0)
            .await
            .expect("create fixture stage");
        pipeline_ops::create_job(
            &self.db, stage.id, "deploy", "deploy", None, None, None, None, None, None, false,
            None, None, None,
        )
        .await
        .expect("create fixture job")
        .id
    }

    async fn read(&self, job_id: i64) -> pipeline_job::Model {
        pipeline_ops::get_job(&self.db, job_id)
            .await
            .expect("read the job")
            .expect("the job is there")
    }

    async fn claim(&self, job_id: i64) -> bool {
        self.claim_as_read(&self.read(job_id).await).await
    }

    async fn claim_as_read(&self, job: &pipeline_job::Model) -> bool {
        pipeline_ops::assign_job_with_mask_snapshot(&self.db, job, self.runner_id, "mask", None)
            .await
            .expect("claim the job")
    }

    /// The runner says that it starts the job it was given.
    async fn starting(&self, job_id: i64) -> tokio::task::JoinHandle<bool> {
        let db = self.db.clone();
        let job = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
        tokio::spawn(async move {
            pipeline_ops::start_runner_job(&db, &job, chrono::Utc::now().naive_utc())
                .await
                .expect("start the job")
        })
    }

    async fn status(&self) -> Option<String> {
        runner_ops::find_by_id(&self.db, self.runner_id)
            .await
            .unwrap()
            .map(|runner| runner.status)
    }

    /// The job waits for the next runner.
    async fn assert_waiting(&self, job_id: i64, what: &str) {
        let job = pipeline_ops::get_job(&self.db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (job.status.as_str(), job.runner_id),
            ("pending", None),
            "{what}"
        );
    }
}

/// card_c4641a4caf48: the runner is told the attempt after the one its job was read
/// at. Another runner may have had the job since and given it back.
#[tokio::test]
async fn a_claim_is_of_the_attempt_the_job_was_read_at() {
    let (db, _temp) = setup().await;
    let asking = Asking::new(&db).await;
    let job_id = asking.pending_job().await;
    let read_before = asking.read(job_id).await;
    assert!(asking.claim(job_id).await);
    let handed_out = asking.read(job_id).await;
    assert_eq!(handed_out.attempt, read_before.attempt + 1);
    assert!(pipeline_ops::hand_back_unstarted_job(&db, &handed_out)
        .await
        .expect("give the job back")
        .is_queued());
    asking.assert_waiting(job_id, "given back").await;

    assert!(
        !asking.claim_as_read(&read_before).await,
        "the runner would be told of attempt 1, and is given the second"
    );
    let waiting = asking.read(job_id).await;
    assert_eq!(
        (waiting.status.as_str(), waiting.runner_id, waiting.attempt),
        ("pending", None, handed_out.attempt)
    );
    assert!(waiting.mask_secrets_encrypted.is_none());

    assert!(asking.claim_as_read(&waiting).await);
    assert_eq!(asking.read(job_id).await.attempt, waiting.attempt + 1);
}

#[tokio::test]
async fn a_runner_that_is_gone_takes_no_job() {
    let (db, _temp) = setup().await;
    for goes in EACH {
        let asking = Asking::new(&db).await;
        let job_id = asking.pending_job().await;
        goes.go(&db, asking.runner_id, asking.repo_id).await;
        assert!(
            !asking.claim(job_id).await,
            "{goes:?}: the claim went through"
        );
        asking.assert_waiting(job_id, &format!("{goes:?}")).await;
    }
}

/// The claim is under way when the runner goes: the job is given out, and the
/// one that ends the runner sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_taken_just_before_the_runner_goes_is_given_back() {
    let (db, _temp) = setup().await;
    for goes in EACH {
        let asking = Asking::new(&db).await;
        let (job_id, runner_id) = (asking.pending_job().await, asking.runner_id);
        let repo_id = asking.repo_id;
        let (taken, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        // What a claim writes with the job; here it only waits.
        let paused: Box<pipeline_ops::HandOutFn> = {
            let (taken, go_on) = (taken.clone(), go_on.clone());
            Box::new(move |_tx| {
                let (taken, go_on) = (taken.clone(), go_on.clone());
                Box::pin(async move {
                    taken.notify_one();
                    go_on.notified().await;
                    Ok(())
                })
            })
        };
        let claiming = {
            let (db, job) = (db.clone(), asking.read(job_id).await);
            tokio::spawn(async move {
                pipeline_ops::assign_job_with_mask_snapshot(
                    &db,
                    &job,
                    runner_id,
                    "mask",
                    Some(&*paused),
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), taken.notified())
            .await
            .expect("the job was taken");
        let going = {
            let db = db.clone();
            tokio::spawn(async move { goes.go(&db, runner_id, repo_id).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        go_on.notify_one();
        assert!(claiming.await.unwrap().expect("claim the job"));
        going.await.unwrap();
        asking.assert_waiting(job_id, &format!("{goes:?}")).await;
    }
}

/// The runner is on its way out when the claim comes: it waits for the outcome
/// and takes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_waits_for_the_removal_under_way() {
    let (db, _temp) = setup().await;
    let asking = Arc::new(Asking::new(&db).await);
    let job_id = asking.pending_job().await;
    let removing = db.begin().await.unwrap();
    runner::Entity::delete_by_id(asking.runner_id)
        .exec(&removing)
        .await
        .unwrap();
    let claiming = {
        let asking = asking.clone();
        tokio::spawn(async move { asking.claim(job_id).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    removing.commit().await.unwrap();
    assert!(!claiming.await.unwrap(), "the claim did not wait");
    asking.assert_waiting(job_id, "removed").await;
}

/// The one that ends the runner has read its jobs already and waits for the
/// first of them, when the runner takes another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_taken_while_the_others_are_settled_is_given_back() {
    let (db, _temp) = setup().await;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        // One writer at a time: nothing is taken in between.
        return;
    }
    for goes in EACH {
        let asking = Asking::new(&db).await;
        let (first, second) = (asking.pending_job().await, asking.pending_job().await);
        assert!(asking.claim(first).await);
        let holding = db.begin().await.unwrap();
        pipeline_job::Entity::find_by_id(first)
            .lock_exclusive()
            .one(&holding)
            .await
            .unwrap()
            .unwrap();
        let going = {
            let (db, runner_id, repo_id) = (db.clone(), asking.runner_id, asking.repo_id);
            tokio::spawn(async move { goes.go(&db, runner_id, repo_id).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(asking.claim(second).await, "the runner is still there");
        holding.rollback().await.unwrap();
        going.await.unwrap();
        for job_id in [first, second] {
            asking.assert_waiting(job_id, &format!("{goes:?}")).await;
        }
    }
}

/// With nothing held in place: whoever comes first, no job is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_order_of_the_two_leaves_a_job_behind() {
    let (db, _temp) = setup().await;
    for round in 0..15 {
        for goes in EACH {
            let asking = Arc::new(Asking::new(&db).await);
            let job_id = asking.pending_job().await;
            let claiming = {
                let asking = asking.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_micros(400 * round)).await;
                    asking.claim(job_id).await
                })
            };
            let going = {
                let (db, runner_id, repo_id) = (db.clone(), asking.runner_id, asking.repo_id);
                tokio::spawn(async move { goes.go(&db, runner_id, repo_id).await })
            };
            claiming.await.unwrap();
            going.await.unwrap();
            asking
                .assert_waiting(job_id, &format!("{goes:?}, round {round}"))
                .await;
        }
    }
}

/// W14H-R2: the runner says that it starts its job while its row goes. It was
/// told to go on, and one that had stopped was `busy` after that, which gave it
/// the next job too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_for_the_end_of_the_runner_under_way() {
    let (db, _temp) = setup().await;
    for removed in [true, false] {
        let asking = Asking::new(&db).await;
        let job_id = asking.pending_job().await;
        assert!(asking.claim(job_id).await);
        let ending = db.begin().await.unwrap();
        if removed {
            runner::Entity::delete_by_id(asking.runner_id)
                .exec(&ending)
                .await
                .unwrap();
        } else {
            runner::Entity::update_many()
                .col_expr(runner::Column::Status, Expr::value("offline"))
                .filter(runner::Column::Id.eq(asking.runner_id))
                .exec(&ending)
                .await
                .unwrap();
        }
        let starting = asking.starting(job_id).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        ending.commit().await.unwrap();
        assert!(!starting.await.unwrap(), "removed: {removed}: it started");
        let job = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
        assert_eq!(job.status, "assigned", "removed: {removed}");
        let status = asking.status().await;
        let expected = (!removed).then(|| "offline".to_string());
        assert_eq!(status, expected, "removed: {removed}");
    }
}

/// A runner that starts its job is `busy` by the same write, and by a start it
/// repeats too.
#[tokio::test]
async fn a_start_makes_the_runner_busy() {
    let (db, _temp) = setup().await;
    let asking = Asking::new(&db).await;
    let job_id = asking.pending_job().await;
    assert!(asking.claim(job_id).await);
    for _ in 0..2 {
        assert!(asking.starting(job_id).await.await.unwrap());
        assert_eq!(asking.status().await.as_deref(), Some("busy"));
    }
}

/// A start and the end of the runner at once: the runner stays gone, and the job
/// is not left to it. Only one that is silent keeps a job it began, until that is
/// ended as lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_order_of_a_start_and_the_end_brings_the_runner_back() {
    let (db, _temp) = setup().await;
    for round in 0..15 {
        for goes in EACH {
            let asking = Asking::new(&db).await;
            let job_id = asking.pending_job().await;
            assert!(asking.claim(job_id).await);
            let going = {
                let (db, runner_id, repo_id) = (db.clone(), asking.runner_id, asking.repo_id);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_micros(300 * round)).await;
                    goes.go(&db, runner_id, repo_id).await
                })
            };
            let started = asking.starting(job_id).await.await.unwrap();
            going.await.unwrap();
            let what = format!("{goes:?}, round {round}, started: {started}");
            let status = asking.status().await;
            assert!(
                matches!(status.as_deref(), None | Some("offline")),
                "{what}: {status:?}"
            );
            let job = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
            let expected = match goes {
                _ if !started => "pending",
                Goes::Silent => "running",
                // It names no job, so the one it began is left to end as lost.
                Goes::Stopped => "running",
                Goes::Removed | Goes::WithItsRepository => "failed",
            };
            assert_eq!(job.status, expected, "{what}");
        }
    }
}
