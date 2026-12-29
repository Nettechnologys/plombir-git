//! Regression coverage for `card_4d1d8b9fba56`.
//!
//! Retiring an unreachable runner is two writes that are only correct together:
//! its jobs go back to the queue, and it goes `offline`. The watchdog made them
//! separately, status first, and `runner_ops::last_words` selects on
//! `status IN ('online', 'busy')` — so a reset that failed after the status
//! landed left the jobs pinned to a runner that branch would never look at
//! again. The loop had written the row out of its own selection, and the rows
//! were left to the ten-minute stuck-job sweep instead of to the sixty-second
//! retry that was supposed to cover them.
//!
//! What these tests hold onto is convergence, not the ordering that happens to
//! produce it: after a failed retirement the runner must still be *selected* by
//! the query that drives the branch.

use rg_db::entities::repository;
use rg_db::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, NotSet, Set, Statement,
};

struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "plombir-git-runner-retirement-{}.db",
            uuid::Uuid::new_v4().simple()
        )))
    }

    fn url(&self) -> String {
        format!("sqlite://{}?mode=rwc", self.0.display())
    }
}

impl Drop for TempDb {
    #[allow(
        clippy::let_underscore_must_use,
        reason = "test cleanup must not hide the assertion that failed"
    )]
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

async fn setup() -> (DatabaseConnection, TempDb) {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, temp)
}

/// A runner holding one `assigned` job, with a heartbeat old enough that the
/// watchdog's own query considers it unreachable.
async fn unreachable_runner_holding_a_job(db: &DatabaseConnection, label: &str) -> (i64, i64) {
    let user = rg_db::ops::user_ops::create_user(
        db,
        &format!("retire-owner-{label}"),
        &format!("retire-owner-{label}@example.invalid"),
        "",
        "Retire Owner",
    )
    .await
    .expect("create fixture user");
    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(format!("retire-{label}")),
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
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo.id,
        "2222222222222222222222222222222222222222",
        "refs/heads/main",
        "push",
        Some(user.id),
    )
    .await
    .expect("create fixture pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
        .await
        .expect("create fixture stage");
    let job = rg_db::ops::pipeline_ops::create_job(
        db, stage.id, "unit", "echo ok", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .expect("create fixture job");
    let (runner, _) = rg_db::ops::runner_ops::register_runner(
        db,
        None,
        repo.id,
        &format!("runner-{label}"),
        r#"["linux"]"#,
        None,
        None,
        None,
    )
    .await
    .expect("register fixture runner");

    assert!(
        rg_db::ops::pipeline_ops::assign_job(db, job.id, runner.id)
            .await
            .expect("assign the fixture job"),
        "the fixture job was not assigned to its runner"
    );
    // A runner is registered `offline` and only goes `online` when it polls, so
    // the fixture has to put it in the state the watchdog actually finds: an
    // online runner whose heartbeat has stopped.
    rg_db::ops::runner_ops::mark_polling_runner_online(db, runner.id)
        .await
        .expect("bring the fixture runner online");
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE runners SET last_seen_at = ? WHERE id = ?",
        ["2024-01-01 00:00:00".into(), runner.id.into()],
    ))
    .await
    .expect("age the runner heartbeat");

    (job.id, runner.id)
}

async fn offline_candidates(db: &DatabaseConnection) -> Vec<i64> {
    let long_ago = chrono::Utc::now() - chrono::Duration::seconds(90);
    rg_db::ops::runner_ops::last_words(db)
        .await
        .expect("read the last words of the runners")
        .into_iter()
        .filter(|(_, heard)| *heard < long_ago)
        .map(|(runner, _)| runner)
        .collect()
}

async fn job_status(db: &DatabaseConnection, job_id: i64) -> String {
    rg_db::ops::pipeline_ops::get_job(db, job_id)
        .await
        .expect("read the job back")
        .expect("the job is still there")
        .status
}

async fn runner_status(db: &DatabaseConnection, runner_id: i64) -> String {
    rg_db::ops::runner_ops::find_by_id(db, runner_id)
        .await
        .expect("read the runner back")
        .expect("the runner is still there")
        .status
}

/// Retire a runner as the watchdog does that has just read its row.
async fn retire(db: &DatabaseConnection, runner_id: i64) -> anyhow::Result<Option<u64>> {
    let runner = rg_db::ops::runner_ops::find_by_id(db, runner_id)
        .await?
        .expect("the runner is there");
    rg_db::ops::runner_ops::retire_unreachable_runner(db, runner_id, runner.last_seen_at)
        .await
        .map(|settled| settled.map(|settled| settled.handed_back))
}

/// The healthy path, so the convergence test below cannot pass by the
/// retirement quietly doing nothing at all.
#[tokio::test]
async fn a_runner_that_stopped_answering_loses_its_jobs_and_its_status() {
    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "healthy").await;

    assert!(
        offline_candidates(&db).await.contains(&runner_id),
        "the fixture runner is not a candidate, so nothing below is being tested"
    );

    let released = retire(&db, runner_id)
        .await
        .expect("retire the unreachable runner");

    assert_eq!(released, Some(1), "the runner's job was not handed back");
    assert_eq!(job_status(&db, job_id).await, "pending");
    assert_eq!(runner_status(&db, runner_id).await, "offline");
    assert!(
        !offline_candidates(&db).await.contains(&runner_id),
        "a retired runner must leave the branch's selection"
    );
}

/// The defect itself: the job reset is refused, and the next tick still has to
/// be able to finish the work — by its *own* query, without the ten-minute
/// stuck-job sweep being involved.
#[tokio::test]
async fn a_refused_job_reset_leaves_the_runner_where_the_next_tick_finds_it() {
    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "refused").await;

    // Take the jobs table away, which is the one failure that can be produced
    // from outside without a fault-injection seam. What it stands in for is any
    // reason the reset does not land: a lock, an outage, a constraint.
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "ALTER TABLE pipeline_jobs RENAME TO pipeline_jobs_hidden".to_string(),
    ))
    .await
    .expect("hide the jobs table");

    let refused = retire(&db, runner_id).await;
    assert!(
        refused.is_err(),
        "the reset was supposed to fail; the rest of this test proves nothing"
    );

    assert_eq!(
        runner_status(&db, runner_id).await,
        "online",
        "the status write landed even though the job reset did not — the runner is now invisible \
         to the branch that was supposed to retry it"
    );
    assert!(
        offline_candidates(&db).await.contains(&runner_id),
        "the next watchdog tick will not select this runner, so its jobs wait on the ten-minute \
         stuck-job sweep instead of on the sixty-second retry"
    );

    // The next tick, with whatever made the reset fail now over.
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "ALTER TABLE pipeline_jobs_hidden RENAME TO pipeline_jobs".to_string(),
    ))
    .await
    .expect("restore the jobs table");

    let released = retire(&db, runner_id)
        .await
        .expect("the retry retires the runner");
    assert_eq!(released, Some(1));
    assert_eq!(job_status(&db, job_id).await, "pending");
    assert_eq!(runner_status(&db, runner_id).await, "offline");
}

async fn start(db: &DatabaseConnection, job_id: i64) -> rg_db::entities::pipeline_job::Model {
    let job = read_job(db, job_id).await;
    assert!(
        rg_db::ops::pipeline_ops::start_runner_job(db, &job, chrono::Utc::now().naive_utc())
            .await
            .expect("start the fixture job")
    );
    read_job(db, job_id).await
}

async fn read_job(db: &DatabaseConnection, job_id: i64) -> rg_db::entities::pipeline_job::Model {
    rg_db::ops::pipeline_ops::get_job(db, job_id)
        .await
        .expect("read the job back")
        .expect("the job is still there")
}

/// card_874068a11b6d: a runner nobody hears from may still be running what it
/// started, so that is ended and not handed to somebody else.
#[tokio::test]
async fn a_started_job_of_a_silent_runner_is_ended_and_not_handed_back() {
    use rg_db::ops::pipeline_ops;

    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "started").await;
    let job = start(&db, job_id).await;

    assert_eq!(
        retire(&db, runner_id)
            .await
            .expect("retire the unreachable runner"),
        Some(0),
        "a job that may still be running was handed back"
    );
    assert_eq!(job_status(&db, job_id).await, "running");

    let ended = pipeline_ops::fail_lost_job(&db, &job, "nobody answers")
        .await
        .expect("end the lost job")
        .expect("nothing was heard of the job");
    assert!(ended.job_completed_now && ended.pipeline_completed_now);
    assert_eq!(
        ended.completed_pipeline.expect("the pipeline ended").status,
        "failed"
    );
    let job = read_job(&db, job_id).await;
    assert_eq!(job.status, "failed");
    assert!(job.finished_at.is_some());
}

/// The sweep reads first and ends later. A runner that came back in between has
/// said so on the job's row.
#[tokio::test]
async fn a_job_heard_of_since_it_was_read_is_not_ended() {
    use rg_db::ops::{pipeline_ops, runner_ops};

    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "came-back").await;
    let as_read = start(&db, job_id).await;
    // Another attempt's name does not keep this one alive.
    runner_ops::update_heartbeat_of_held_jobs(&db, runner_id, &[(job_id, Some(7))])
        .await
        .expect("a heartbeat about another attempt");
    assert_eq!(read_job(&db, job_id).await.updated_at, as_read.updated_at);

    runner_ops::update_heartbeat_of_held_jobs(&db, runner_id, &[(job_id, Some(as_read.attempt))])
        .await
        .expect("the runner names its job");
    assert!(pipeline_ops::fail_lost_job(&db, &as_read, "too late")
        .await
        .expect("the job is left alone")
        .is_none());
    assert_eq!(job_status(&db, job_id).await, "running");
}

/// card_cfca8288b50e: the same for the runner itself, and for a job whose runner
/// has no row.
#[tokio::test]
async fn who_was_heard_of_since_the_watchdog_looked_stays_at_work() {
    use rg_db::ops::{pipeline_ops, runner_ops};

    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "spoke-up").await;
    let as_read = runner_ops::find_by_id(&db, runner_id)
        .await
        .expect("read the runner")
        .expect("the runner is there");
    runner_ops::update_heartbeat(&db, runner_id)
        .await
        .expect("the runner says that it is there");
    assert_eq!(
        runner_ops::retire_unreachable_runner(&db, runner_id, as_read.last_seen_at)
            .await
            .expect("the runner is left alone")
            .map(|settled| settled.handed_back),
        None
    );
    assert_eq!(runner_status(&db, runner_id).await, "online");
    assert_eq!(
        job_status(&db, job_id).await,
        "assigned",
        "a job was taken from a runner that is there"
    );

    let as_read = start(&db, job_id).await;
    runner_ops::update_heartbeat_of_held_jobs(&db, runner_id, &[(job_id, Some(as_read.attempt))])
        .await
        .expect("something is heard of the job");
    assert!(!pipeline_ops::reset_stuck_job(&db, &as_read)
        .await
        .expect("the job is left alone")
        .is_queued());
    assert_eq!(job_status(&db, job_id).await, "running");

    let unchanged = read_job(&db, job_id).await;
    assert!(pipeline_ops::reset_stuck_job(&db, &unchanged)
        .await
        .expect("nothing was heard of the job since")
        .is_queued());
    assert_eq!(job_status(&db, job_id).await, "pending");
}

/// A stop gives back what the stopping process has, and a report about an
/// attempt that was given back settles nothing.
#[tokio::test]
async fn a_stop_hands_back_only_what_the_runner_names() {
    use rg_db::ops::{pipeline_ops, pipeline_step_ops, runner_ops};

    let (db, _temp) = setup().await;
    let (job_id, runner_id) = unreachable_runner_holding_a_job(&db, "stops").await;
    pipeline_step_ops::create_job_steps(&db, job_id, "[]", &["Deploy".to_string()])
        .await
        .expect("give the job a step");
    let first = start(&db, job_id).await;

    assert!(runner_ops::stop_runner_holding(&db, runner_id, &[])
        .await
        .expect("stop without a job")
        .is_some());
    assert_eq!(
        job_status(&db, job_id).await,
        "running",
        "a job of an earlier process was handed back"
    );
    assert!(
        runner_ops::stop_runner_holding(&db, runner_id, &[(job_id, Some(first.attempt))])
            .await
            .expect("stop with the job")
            .is_some()
    );
    assert_eq!(job_status(&db, job_id).await, "pending");

    // The same runner takes it again; the report of the first attempt was read
    // against the row before that.
    assert!(pipeline_ops::assign_job(&db, job_id, runner_id)
        .await
        .expect("claim the job again"));
    let second = start(&db, job_id).await;
    assert_eq!(second.attempt, first.attempt + 1);
    let late = pipeline_ops::finish_runner_job(
        &db,
        runner_id,
        &first,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .expect("a late report is not an error");
    assert!(!late.job_settled);
    assert_eq!(job_status(&db, job_id).await, "running");

    // Nor does it say anything about the second one's step and outputs.
    let step = pipeline_step_ops::StepReport {
        number: 1,
        status: "running",
        conclusion: None,
        exit_code: None,
        log: None,
    };
    for (attempt, recorded) in [(&first, false), (&second, true)] {
        assert_eq!(
            pipeline_step_ops::report_runner_job_step(&db, attempt, &step)
                .await
                .expect("report a step"),
            recorded,
            "attempt {}",
            attempt.attempt
        );
        assert_eq!(
            pipeline_step_ops::record_runner_job_outputs(&db, attempt, "{}")
                .await
                .expect("record the outputs"),
            recorded,
            "attempt {}",
            attempt.attempt
        );
    }
}

/// The sweep of stuck jobs lists one nobody started, and its runner starts it
/// before the sweep gets there.
#[tokio::test]
async fn a_job_started_since_it_was_read_is_not_handed_back() {
    use rg_db::ops::pipeline_ops;

    let (db, _temp) = setup().await;
    let (job_id, _) = unreachable_runner_holding_a_job(&db, "just-started").await;
    let as_read = read_job(&db, job_id).await;
    start(&db, job_id).await;

    assert!(!pipeline_ops::hand_back_unstarted_job(&db, &as_read)
        .await
        .expect("the job is left alone")
        .is_queued());
    assert_eq!(job_status(&db, job_id).await, "running");
}
