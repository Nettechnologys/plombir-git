//! card_1b92e8cd8839: a job that a runner has begun does not run a second time
//! by itself because an administrator removed the runner, or because a runner
//! that does not name its jobs (below protocol 9, v0.4.6 and older) was stopped.
//!
//! Both used to put every job of the runner back in the queue, where the next
//! runner took it at once and a half-done deploy ran again.

use axum::http::StatusCode;
use rg_db::entities::runner;
use sea_orm::{
    sea_query::Expr, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait,
};

use super::runner_concurrency_group_tests::{another_runner, handed_out, in_one_group, waits_for};
use super::runner_lost_job_tests::{job_log, seed, Seeded};
use crate::common::{register_full, spawn_test_app_with_db};

/// An administrator removes the runner of `job`.
async fn remove(base: &str, db: &rg_db::DatabaseConnection, job: &Seeded, admin: &str) {
    let (token, admin_id) = register_full(base, admin, &format!("{admin}@example.test")).await;
    rg_db::ops::user_ops::update_by_id(db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .unwrap();
    let removed = reqwest::Client::new()
        .delete(format!("{base}/api/v1/admin/runners/{}", job.runner_id))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
}

/// The runner of `job` stops as v0.4.6 does: it does not say what it holds.
async fn stop_without_a_word(base: &str, job: &Seeded) {
    let stopped = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/deregister",
            job.runner_id
        ))
        .bearer_auth(&job.token)
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);
}

/// `job` ended, says why, and no runner is given it again.
async fn assert_ended(base: &str, db: &rg_db::DatabaseConnection, job: &Seeded, reason: &str) {
    assert_eq!(job.job(db).await.status, "failed");
    assert_eq!(job.pipeline_status(db).await, "failed");
    let log = job_log(db, job.job_id).await;
    assert!(log.contains(reason), "{log:?}");
    assert!(log.contains("not run again by itself"), "{log:?}");
    let idle = another_runner(db, job, "idle-after").await;
    assert_eq!(handed_out(idle.poll_briefly(base, "none").await), None);
}

#[tokio::test]
async fn a_begun_job_of_a_removed_runner_ends_with_the_reason_and_does_not_run_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let begun = seed(&base, &db, "removed-begun", "echo deploy").await;
    begun.begin(&base).await;
    remove(&base, &db, &begun, "removes-begun").await;
    assert_ended(&base, &db, &begun, "its runner was removed").await;
}

#[tokio::test]
async fn a_begun_job_of_a_stopped_old_runner_ends_with_the_reason_and_does_not_run_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let begun = seed(&base, &db, "old-begun", "echo deploy").await;
    begun.begin(&base).await;
    stop_without_a_word(&base, &begun).await;
    assert_ended(&base, &db, &begun, "its runner was stopped").await;
}

#[tokio::test]
async fn a_job_that_was_only_handed_out_goes_to_the_next_runner() {
    let (base, db) = spawn_test_app_with_db().await;
    for (name, removed) in [("removed-waiting", true), ("old-waiting", false)] {
        let waiting = seed(&base, &db, name, "echo deploy").await;
        waiting.poll(&base, "none").await.expect("the job");
        if removed {
            remove(&base, &db, &waiting, "removes-waiting").await;
        } else {
            stop_without_a_word(&base, &waiting).await;
        }
        let next = another_runner(&db, &waiting, "next").await;
        assert_eq!(
            handed_out(next.poll(&base, "none").await),
            Some(waiting.job_id),
            "{name}"
        );
    }
}

/// All the jobs of one runner in one pipeline: the first to end must not leave
/// the pipeline waiting for the second.
#[tokio::test]
async fn a_pipeline_with_two_begun_jobs_of_a_removed_runner_ends() {
    let (base, db) = spawn_test_app_with_db().await;
    let first = seed(&base, &db, "removed-two", "echo deploy").await;
    let stage_id = first.job(&db).await.stage_id;
    let second = rg_db::ops::pipeline_ops::create_job(
        &db, stage_id, "deploy 2", "deploy", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .unwrap();
    first.begin(&base).await;
    assert!(
        rg_db::ops::pipeline_ops::assign_job(&db, second.id, first.runner_id)
            .await
            .unwrap()
    );
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, second.id, None)
            .await
            .unwrap()
    );
    remove(&base, &db, &first, "removes-two").await;
    assert_ended(&base, &db, &first, "its runner was removed").await;
    let second = rg_db::ops::pipeline_ops::get_job(&db, second.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.status, "failed");
}

/// The removed runner finds out by its next request, fifteen seconds later at
/// most, and the job is at work until then. It cannot report its end any more.
#[tokio::test]
async fn a_group_waits_for_the_begun_job_of_a_removed_runner() {
    let (base, db) = spawn_test_app_with_db().await;
    let begun = seed(&base, &db, "removed-group", "deploy").await;
    let next = begun.next_job(&db).await;
    in_one_group(&db, &[&begun, &next]).await;
    begun.begin(&base).await;
    remove(&base, &db, &begun, "removes-group").await;

    let idle = another_runner(&db, &next, "idle").await;
    assert_eq!(begun.job(&db).await.status, "failed");
    assert_eq!(
        handed_out(idle.poll_briefly(&base, "none").await),
        None,
        "the next deploy began beside the one of the removed runner"
    );
    assert_eq!(waits_for(&db, &next).await, Some(begun.pipeline_id));

    db.execute_unprepared("UPDATE runner_job_stops SET held_until = '2026-01-01T00:00:00+00:00'")
        .await
        .unwrap();
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id)
    );
}

/// A runner of v0.4.6 stops its job before it says that it stops, so there is
/// nothing to wait for.
#[tokio::test]
async fn a_group_goes_on_at_once_after_the_stop_of_an_old_runner() {
    let (base, db) = spawn_test_app_with_db().await;
    let begun = seed(&base, &db, "old-group", "deploy").await;
    let next = begun.next_job(&db).await;
    in_one_group(&db, &[&begun, &next]).await;
    begun.begin(&base).await;
    stop_without_a_word(&base, &begun).await;

    assert_eq!(begun.job(&db).await.status, "failed");
    assert_eq!(waits_for(&db, &next).await, None);
    let idle = another_runner(&db, &next, "idle").await;
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id)
    );
}

/// W14H-R1: the question for work was asked before the runner was removed or
/// stopped, and it stays open for half a minute. A job that comes up meanwhile
/// was handed out in its answer, with every secret of the repository, and then
/// waited ten minutes for a runner that could not start it.
#[tokio::test]
async fn a_question_that_is_still_open_gives_a_runner_that_is_gone_no_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let asked = |name: &'static str, removed: bool| {
        let (base, db) = (base.clone(), db.clone());
        async move {
            let runner = seed(&base, &db, name, "echo first").await;
            assert!(
                rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, runner.pipeline_id)
                    .await
                    .unwrap()
            );
            let question = runner.call(reqwest::Method::GET, &base, "jobs/poll?timeout=15", "none");
            let meanwhile = async {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                if removed {
                    remove(&base, &db, &runner, "removes-asking").await;
                } else {
                    stop_without_a_word(&base, &runner).await;
                }
                runner.next_job(&db).await
            };
            let asked_at = std::time::Instant::now();
            let question = async { (question.await, asked_at.elapsed()) };
            let ((answer, waited), waiting) = tokio::join!(question, meanwhile);
            let status = answer.status();
            let body = answer.text().await.unwrap();
            let expected = if removed {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::NO_CONTENT
            };
            assert_eq!(status, expected, "{name}: {body}");
            // Not because its time was up.
            assert!(waited.as_secs() < 10, "{name}: answered after {waited:?}");
            let next = another_runner(&db, &waiting, "next").await;
            assert_eq!(
                handed_out(next.poll(&base, "none").await),
                Some(waiting.job_id),
                "{name}"
            );
        }
    };
    tokio::join!(asked("asks-removed", true), asked("asks-stopped", false));
}

/// W14H-R2: a runner that was removed or stopped while it said that it starts a
/// job was answered `200`, and v0.4.6 then ran the whole script of a job that had
/// ended. A stopped one was `busy` after that, and was given the next job.
#[tokio::test]
async fn a_runner_that_goes_while_it_starts_a_job_is_told_not_to() {
    let (base, db) = spawn_test_app_with_db().await;
    for (name, removed) in [("starts-removed", true), ("starts-stopped", false)] {
        let job = seed(&base, &db, name, "echo deploy").await;
        let attempt = job.poll(&base, "none").await.expect("the job")["attempt"]
            .as_i64()
            .unwrap();
        let ending = db.begin().await.unwrap();
        if removed {
            runner::Entity::delete_by_id(job.runner_id)
                .exec(&ending)
                .await
                .unwrap();
        } else {
            runner::Entity::update_many()
                .col_expr(runner::Column::Status, Expr::value("offline"))
                .filter(runner::Column::Id.eq(job.runner_id))
                .exec(&ending)
                .await
                .unwrap();
        }
        let (answer, ()) = tokio::join!(
            job.report(&base, "start", attempt, serde_json::json!({})),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                ending.commit().await.unwrap();
            }
        );
        let expected = if removed {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::CONFLICT
        };
        assert_eq!(answer, expected, "{name}");
        assert_eq!(job.job(&db).await.status, "assigned", "{name}");
        let runner = rg_db::ops::runner_ops::find_by_id(&db, job.runner_id)
            .await
            .unwrap();
        assert!(
            runner.is_none_or(|runner| runner.status == "offline"),
            "{name}: the runner is back"
        );
    }
}
