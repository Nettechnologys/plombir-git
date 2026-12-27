//! The log of a job on an external runner: while the job runs, and when it does
//! not come to its own end.
//!
//! The runner is the real one, against the live router: what is asserted is what
//! somebody who opens the job's page reads.

use rg_db::ops::{pipeline_ops, pipeline_step_ops};
use rg_db::DatabaseConnection;

use crate::common::spawn_test_app_with_db;
use crate::runner_cancel_tests::{
    repo_with_a_publishing_job, spawn_runner, wait_for_job_status, FAST, SETTLE,
};

async fn log_of(db: &DatabaseConnection, job_id: i64) -> String {
    pipeline_ops::get_job_log_slice(db, job_id, 0, 1 << 20)
        .await
        .unwrap()
        .unwrap()
        .content
        .unwrap_or_default()
}

/// What a job may take, and the steps it runs as, if it does.
async fn shape_job(db: &DatabaseConnection, job_id: i64, seconds: i64, steps: &[(&str, &str)]) {
    use sea_orm::ConnectionTrait;
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET timeout_seconds = {seconds} WHERE id = {job_id}"
    ))
    .await
    .unwrap();
    if steps.is_empty() {
        return;
    }
    let names: Vec<String> = steps.iter().map(|(name, _)| name.to_string()).collect();
    let steps: Vec<_> = steps
        .iter()
        .map(|(name, run)| serde_json::json!({"name": name, "run": run, "shell": "sh"}))
        .collect();
    let steps = serde_json::to_string(&steps).unwrap();
    pipeline_step_ops::create_job_steps(db, job_id, &steps, &names)
        .await
        .unwrap();
}

/// card_5d7e93c6948a: the log of a job that ran out of time ends with the reason;
/// what the job had printed stands before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_out_of_time_keeps_what_it_printed() {
    let (base, db) = spawn_test_app_with_db().await;
    let script = "PATH=/usr/bin:/bin; echo first line said this; exec sleep 60";
    let (repo_id, _, job_id) = repo_with_a_publishing_job(&base, &db, "slow-owner", script).await;
    shape_job(&db, job_id, 3, &[]).await;
    let (_, stop, agent) = spawn_runner(&base, &db, repo_id, FAST).await;
    wait_for_job_status(&db, job_id, "failed").await;
    assert_eq!(
        log_of(&db, job_id).await,
        "first line said this\nJob timed out after 3 seconds\n"
    );
    stop.send(()).unwrap();
    tokio::time::timeout(SETTLE, agent).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_of_steps_out_of_time_keeps_what_they_printed() {
    let (base, db) = spawn_test_app_with_db().await;
    let (repo_id, _, job_id) =
        repo_with_a_publishing_job(&base, &db, "slow-steps-owner", "true").await;
    let steps = [
        ("First", "echo first step said this"),
        ("Second", "echo second step begins; sleep 60"),
    ];
    shape_job(&db, job_id, 4, &steps).await;
    let (_, stop, agent) = spawn_runner(&base, &db, repo_id, FAST).await;
    wait_for_job_status(&db, job_id, "failed").await;
    assert_eq!(
        log_of(&db, job_id).await,
        "▶ step 1/2: First — success\nfirst step said this\n\
         ▶ step 2/2: Second — cancelled\nsecond step begins\n\
         Job timed out after 4 seconds\n"
    );
    let second = pipeline_step_ops::find_job_step(&db, job_id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.status, "cancelled");
    assert_eq!(second.log.as_deref(), Some("second step begins\n"));
    stop.send(()).unwrap();
    tokio::time::timeout(SETTLE, agent).await.unwrap().unwrap();
}

/// card_55ccc94b2628: what a step prints is in the log while the step runs, with
/// what the steps before it printed, and stays there when the job is canceled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_output_of_a_step_is_shown_while_it_runs_and_outlives_a_cancel() {
    let (base, db) = spawn_test_app_with_db().await;
    let (repo_id, pipeline_id, job_id) =
        repo_with_a_publishing_job(&base, &db, "live-steps-owner", "true").await;
    let steps = [
        (
            "First",
            "echo '::add-mask::flamingo'; echo first saw flamingo",
        ),
        ("Second", "echo second sees flamingo; sleep 60"),
    ];
    shape_job(&db, job_id, 300, &steps).await;
    let (_, stop, agent) = spawn_runner(&base, &db, repo_id, FAST).await;
    let deadline = tokio::time::Instant::now() + SETTLE;
    while !log_of(&db, job_id).await.contains("second sees") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the running step shows nothing: {:?}",
            log_of(&db, job_id).await
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let shown = "▶ step 1/2: First\n::add-mask::***\nfirst saw ***\n\
                 ▶ step 2/2: Second\nsecond sees ***\n";
    assert_eq!(log_of(&db, job_id).await, shown);
    wait_for_job_status(&db, job_id, "running").await;

    assert!(pipeline_ops::cancel_pipeline_chain(&db, pipeline_id)
        .await
        .unwrap());
    stop.send(()).unwrap();
    tokio::time::timeout(SETTLE, agent).await.unwrap().unwrap();
    wait_for_job_status(&db, job_id, "canceled").await;
    let log = log_of(&db, job_id).await;
    assert!(log.starts_with(shown), "{log:?}");
}
