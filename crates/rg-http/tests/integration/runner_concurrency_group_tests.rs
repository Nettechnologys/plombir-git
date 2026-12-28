//! A `concurrency.group` stays busy while a canceled job is still at work on a
//! registered runner (card_61894acf4908).
//!
//! The server ends a canceled job in its database at once. The runner hears of
//! it within fifteen seconds, stops the job, and reports its end, which is
//! answered `409` because the job has ended already. In between the next deploy
//! of the group used to begin beside the canceled one.
//!
//! The runner here is what one sends over HTTP, one request at a time.

use axum::http::StatusCode;
use rg_db::entities::runner_job_stop;
use sea_orm::sea_query::Expr;
use sea_orm::{ConnectionTrait, EntityTrait, IntoActiveModel};

use rg_http::hearing::Hearing;

use super::runner_lost_job_tests::{seed, Seeded};

use crate::common::spawn_test_app_with_db;

/// The pipelines of `jobs` are of one group, in this order.
pub(crate) async fn in_one_group(db: &rg_db::DatabaseConnection, jobs: &[&Seeded]) {
    for job in jobs {
        db.execute_unprepared(&format!(
            "UPDATE pipelines SET concurrency_group = 'deploy', concurrency_key = 'deploy' \
             WHERE id = {}",
            job.pipeline_id
        ))
        .await
        .unwrap();
    }
}

/// The pipeline the one of `job` waits for, as its page says.
pub(crate) async fn waits_for(db: &rg_db::DatabaseConnection, job: &Seeded) -> Option<i64> {
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, job.pipeline_id)
        .await
        .unwrap()
        .unwrap();
    rg_db::ops::pipeline_concurrency_ops::waits_for(db, &[pipeline])
        .await
        .unwrap()
        .remove(&job.pipeline_id)
}

/// Another runner of the same repository.
pub(crate) async fn another_runner(
    db: &rg_db::DatabaseConnection,
    job: &Seeded,
    name: &str,
) -> Seeded {
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(db, job.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    let (runner, token) =
        rg_db::ops::runner_ops::register_runner(db, None, repo_id, name, "[]", None, None, None)
            .await
            .unwrap();
    Seeded {
        runner_id: runner.id,
        token,
        pipeline_id: job.pipeline_id,
        job_id: job.job_id,
    }
}

pub(crate) fn handed_out(polled: Option<serde_json::Value>) -> Option<i64> {
    polled.map(|job| job["job_id"].as_i64().expect("the id of a job"))
}

/// A deploy that runs and is canceled, and the next one of its group.
async fn canceled_mid_job(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
) -> (Seeded, Seeded, i64) {
    let canceled = seed(base, db, name, "deploy").await;
    let next = canceled.next_job(db).await;
    in_one_group(db, &[&canceled, &next]).await;
    let attempt = canceled.begin(base).await;
    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, canceled.pipeline_id)
            .await
            .unwrap()
    );
    (canceled, next, attempt)
}

#[tokio::test]
async fn a_group_is_busy_until_the_runner_has_stopped_the_canceled_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let (canceled, next, attempt) = canceled_mid_job(&base, &db, "group-stops").await;
    let idle = another_runner(&db, &next, "idle").await;

    assert_eq!(
        handed_out(idle.poll_briefly(&base, "none").await),
        None,
        "the next deploy began while the canceled one was at work"
    );
    assert_eq!(waits_for(&db, &next).await, Some(canceled.pipeline_id));

    assert_eq!(
        canceled
            .report(
                &base,
                "finish",
                attempt,
                serde_json::json!({"status": "failed", "exit_code": -1})
            )
            .await,
        StatusCode::CONFLICT
    );
    assert_eq!(waits_for(&db, &next).await, None);
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id),
        "the canceled job has stopped, and its group is still busy"
    );
}

/// A runner that was killed, or one of an old version that never asks whether
/// its job was canceled, reports nothing. It does not keep the group for ever.
#[tokio::test]
async fn a_group_does_not_wait_for_ever_for_a_runner_that_says_nothing() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_canceled, next, _attempt) = canceled_mid_job(&base, &db, "group-silence").await;
    let idle = another_runner(&db, &next, "idle").await;
    assert_eq!(
        handed_out(idle.poll_briefly(&base, "none").await),
        None,
        "the next deploy began while the canceled one was at work"
    );

    db.execute_unprepared("UPDATE runner_job_stops SET held_until = '2026-01-01T00:00:00+00:00'")
        .await
        .unwrap();
    assert_eq!(waits_for(&db, &next).await, None);
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id)
    );
}

/// W11B-N2: what a runner never reported stayed in the table for as long as its
/// job did.
#[tokio::test]
async fn a_hold_that_is_over_leaves_no_row() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let (_canceled, next, _attempt) = canceled_mid_job(&base, &db, "group-overdue").await;
    let holds = || async {
        runner_job_stop::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len()
    };

    rg_http::sweep_stuck_jobs(&state, &Hearing::default()).await;
    assert_eq!(holds().await, 1, "a hold that is not over was forgotten");
    assert!(waits_for(&db, &next).await.is_some());

    db.execute_unprepared("UPDATE runner_job_stops SET held_until = '2026-01-01T00:00:00+00:00'")
        .await
        .unwrap();
    rg_http::sweep_stuck_jobs(&state, &Hearing::default()).await;
    assert_eq!(holds().await, 0, "a hold that is over was kept");
}

/// card_77dbcc2f4a5c: the database was away for longer than the term. The runner
/// could not report in that time, and has what was left of it afterwards.
#[tokio::test]
async fn a_hold_does_not_run_out_while_no_runner_can_be_heard() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let (canceled, next, attempt) = canceled_mid_job(&base, &db, "group-outage").await;
    let idle = another_runner(&db, &next, "idle").await;
    let set = |held_until: i64, heard_at: i64| {
        let db = &db;
        async move {
            let at = |seconds| chrono::Utc::now() + chrono::Duration::seconds(seconds);
            runner_job_stop::Entity::update_many()
                .col_expr(
                    runner_job_stop::Column::HeldUntil,
                    Expr::value(at(held_until)),
                )
                .col_expr(runner_job_stop::Column::HeardAt, Expr::value(at(heard_at)))
                .exec(db)
                .await
                .unwrap();
        }
    };
    let left = || async {
        let hold = runner_job_stop::Entity::find().one(&db).await.unwrap();
        (hold.expect("the hold").held_until - chrono::Utc::now()).num_seconds()
    };
    let mut hearing = Hearing::default();

    // It had two minutes left when the database went away for ten.
    set(-8 * 60, -10 * 60).await;
    assert_eq!(waits_for(&db, &next).await, Some(canceled.pipeline_id));
    assert_eq!(
        handed_out(idle.poll_briefly(&base, "none").await),
        None,
        "the next deploy began before the runner could report"
    );
    rg_http::sweep_stuck_jobs(&state, &hearing).await;
    hearing.listen(std::time::Instant::now(), &db, &db).await;
    assert!((110..=120).contains(&left().await), "{}", left().await);
    hearing.listen(std::time::Instant::now(), &db, &db).await;
    assert!((110..=120).contains(&left().await), "{}", left().await);
    assert_eq!(handed_out(idle.poll_briefly(&base, "none").await), None);

    // The clock was set back by an hour.
    set(3600 + 120, 3600).await;
    hearing.listen(std::time::Instant::now(), &db, &db).await;
    assert!((110..=120).contains(&left().await), "{}", left().await);

    // One that was over before the database went away stays so.
    set(-11 * 60, -10 * 60).await;
    assert_eq!(waits_for(&db, &next).await, None);
    hearing.listen(std::time::Instant::now(), &db, &db).await;
    assert_eq!(waits_for(&db, &next).await, None);

    // The runner is there again, and reports.
    set(-8 * 60, -10 * 60).await;
    let failed = serde_json::json!({"status": "failed", "exit_code": -1});
    let answer = canceled.report(&base, "finish", attempt, failed).await;
    assert_eq!(answer, StatusCode::CONFLICT);
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id)
    );
}

/// W21CI-R1: a hold that had run out was taken, half a minute later, for one that no
/// server had listened to, and held its group again.
#[tokio::test]
async fn a_hold_that_is_over_never_holds_its_group_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let (canceled, next, _attempt) = canceled_mid_job(&base, &db, "group-over").await;
    let db = &db;
    let hold = || async { runner_job_stop::Entity::find().one(db).await.unwrap() };
    let first = hold().await.expect("the hold");
    // Time passes: what is written down is that much older.
    let pass = |milliseconds: i64| async move {
        if let Some(hold) = hold().await {
            let by = chrono::Duration::milliseconds(milliseconds);
            runner_job_stop::Entity::update_many()
                .col_expr(
                    runner_job_stop::Column::HeldUntil,
                    Expr::value(hold.held_until - by),
                )
                .col_expr(
                    runner_job_stop::Column::HeardAt,
                    Expr::value(hold.heard_at.map(|heard_at| heard_at - by)),
                )
                .exec(db)
                .await
                .unwrap();
        }
    };

    // The watchdog listens every ten seconds and a little, and sweeps after every
    // sixth time. The term ends at any point of that, and it may sweep first, too, or
    // not listen for a while once the term is over.
    for (sweeps_first, pauses) in [(false, false), (true, false), (false, true), (true, true)] {
        for phase in 0..6 {
            let case = format!("phase {phase}, sweeps first: {sweeps_first}, pauses: {pauses}");
            let now = chrono::Utc::now();
            let mut again = first.clone();
            again.heard_at = Some(now);
            again.held_until = now + chrono::Duration::seconds(15);
            runner_job_stop::Entity::delete_many()
                .exec(db)
                .await
                .unwrap();
            runner_job_stop::Entity::insert(again.into_active_model())
                .exec_without_returning(db)
                .await
                .unwrap();
            let mut hearing = Hearing::default();
            let mut was_free = false;
            for tick in 1..=12 {
                let is_pause = pauses && tick == 4;
                pass(if is_pause { 45_000 } else { 10_010 }).await;
                let is_busy = waits_for(db, &next).await == Some(canceled.pipeline_id);
                assert!(!(was_free && is_busy), "{case}, tick {tick}: before");
                let sweeps = (tick + phase) % 6 == 0;
                if sweeps && sweeps_first {
                    rg_http::sweep_stuck_jobs(&state, &hearing).await;
                }
                hearing.listen(std::time::Instant::now(), db, db).await;
                let is_busy = waits_for(db, &next).await.is_some();
                assert_eq!(is_busy, tick < 2, "{case}, tick {tick}: after");
                was_free = !is_busy;
                if sweeps && !sweeps_first {
                    rg_http::sweep_stuck_jobs(&state, &hearing).await;
                    assert_eq!(hold().await.is_some(), is_busy, "{case}, tick {tick}");
                }
            }
            assert!(hold().await.is_none(), "{case}: it is still there");
        }
    }
}

/// `strategy.fail-fast` cancels the variants that run beside the one that
/// failed, and with that the pipeline is over.
#[tokio::test]
async fn a_group_is_busy_while_a_variant_canceled_by_fail_fast_is_at_work() {
    let (base, db) = spawn_test_app_with_db().await;
    let failing = seed(&base, &db, "group-matrix", "exit 1").await;
    let stage_id = failing.job(&db).await.stage_id;
    let variant = rg_db::ops::pipeline_ops::create_job(
        &db, stage_id, "deploy 2", "deploy", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET matrix_group = 'deploy', matrix_fail_fast = 1 \
         WHERE stage_id = {stage_id}"
    ))
    .await
    .unwrap();
    let next = failing.next_job(&db).await;
    in_one_group(&db, &[&failing, &next]).await;
    let mut slow = another_runner(&db, &failing, "slow").await;
    slow.job_id = variant.id;
    let failed = failing.begin(&base).await;
    let canceled = slow.begin(&base).await;
    let ended = serde_json::json!({"status": "failed", "exit_code": 1});
    assert_eq!(
        failing.report(&base, "finish", failed, ended.clone()).await,
        StatusCode::OK
    );
    assert_eq!(slow.job(&db).await.status, "canceled");
    assert_eq!(failing.pipeline_status(&db).await, "failed");

    assert_eq!(
        handed_out(failing.poll_briefly(&base, "none").await),
        None,
        "the next deploy began while a canceled variant of this one was at work"
    );
    assert_eq!(
        slow.report(&base, "finish", canceled, ended).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        handed_out(failing.poll(&base, "none").await),
        Some(next.job_id)
    );
}

/// The server refuses the start of a job that has ended, so one that was handed
/// out and not started never runs.
#[tokio::test]
async fn a_canceled_job_that_never_started_holds_no_group() {
    let (base, db) = spawn_test_app_with_db().await;
    let canceled = seed(&base, &db, "group-unstarted", "deploy").await;
    let next = canceled.next_job(&db).await;
    in_one_group(&db, &[&canceled, &next]).await;
    assert_eq!(
        handed_out(canceled.poll(&base, "none").await),
        Some(canceled.job_id)
    );
    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, canceled.pipeline_id)
            .await
            .unwrap()
    );
    let idle = another_runner(&db, &next, "idle").await;
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id)
    );
}
