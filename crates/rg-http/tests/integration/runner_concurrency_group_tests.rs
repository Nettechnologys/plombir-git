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

/// Add a repository-wide CI secret to the repository of `job` so its poll
/// snapshot holds a real encrypted secret value.
async fn add_repo_secret(
    db: &rg_db::DatabaseConnection,
    job: &Seeded,
    name: &str,
    plaintext: &str,
) {
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, job.pipeline_id)
        .await
        .unwrap()
        .unwrap();
    let repo = rg_db::ops::repo_ops::find_by_id(db, pipeline.repo_id)
        .await
        .unwrap()
        .unwrap();
    let key = rg_core::auth::encryption::derive_key(crate::common::TEST_ENCRYPTION_KEY);
    let encrypted = rg_core::auth::encryption::encrypt(plaintext, &key).unwrap();
    rg_db::ops::ci_secret_ops::upsert(db, repo.id, None, name, &encrypted, repo.owner_id)
        .await
        .unwrap()
        .unwrap();
}

/// Canceled job with non-empty `outputs`: clearing `mask_secrets_encrypted` on
/// cancel must not turn `POST .../finish` into a 500 that leaves the runner
/// retrying and the concurrency group held. The server must skip `outputs`,
/// reach `finish_runner_job`, return 409, leave `outputs`/`environment_url`
/// empty and `mask_secrets_encrypted` `NULL`, and release both runner and group.
#[tokio::test]
async fn a_canceled_job_finish_with_outputs_returns_conflict_and_frees_group_and_runner() {
    let (base, db) = spawn_test_app_with_db().await;
    let secret = "cancel-finish-secret-value";
    let canceled = seed(&base, &db, "group-cancel-outputs", "deploy").await;
    add_repo_secret(&db, &canceled, "DEPLOY_SECRET", secret).await;
    let next = canceled.next_job(&db).await;
    in_one_group(&db, &[&canceled, &next]).await;
    let attempt = canceled.begin(&base).await;

    let running = canceled.job(&db).await;
    assert!(
        running.mask_secrets_encrypted.is_some(),
        "running job must carry its sealed secret snapshot before cancel"
    );
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(&db, canceled.runner_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "busy"
    );

    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, canceled.pipeline_id)
            .await
            .unwrap()
    );
    let after_cancel = canceled.job(&db).await;
    assert_eq!(after_cancel.status, "canceled");
    assert_eq!(
        after_cancel.mask_secrets_encrypted, None,
        "cancellation must clear mask_secrets_encrypted"
    );

    let idle = another_runner(&db, &next, "idle").await;
    assert_eq!(
        handed_out(idle.poll_briefly(&base, "none").await),
        None,
        "concurrency group must stay held until the canceled job reports finish"
    );
    assert_eq!(waits_for(&db, &next).await, Some(canceled.pipeline_id));

    let finish_status = canceled
        .report(
            &base,
            "finish",
            attempt,
            serde_json::json!({
                "status": "success",
                "exit_code": 0,
                "outputs": {
                    "result": format!("leaked={secret}"),
                    rg_core::ci::ENVIRONMENT_URL: "https://deploy.example.com/preview",
                },
            }),
        )
        .await;
    assert_eq!(
        finish_status,
        StatusCode::CONFLICT,
        "late finish with outputs for a canceled job must answer 409, not 500"
    );

    let settled = canceled.job(&db).await;
    assert_eq!(settled.status, "canceled");
    assert_eq!(settled.outputs, None, "canceled job must not store outputs");
    assert_eq!(
        settled.environment_url, None,
        "canceled job must not store environment_url"
    );
    assert_eq!(
        settled.mask_secrets_encrypted, None,
        "mask snapshot must remain NULL after late finish"
    );
    assert!(
        runner_job_stop::Entity::find_by_id(canceled.job_id)
            .one(&db)
            .await
            .unwrap()
            .is_none(),
        "finish_runner_job must confirm has_stopped and delete runner_job_stops"
    );
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(&db, canceled.runner_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "online",
        "runner must be freed back to online after late finish"
    );
    assert_eq!(waits_for(&db, &next).await, None);
    assert_eq!(
        handed_out(idle.poll(&base, "none").await),
        Some(next.job_id),
        "concurrency group must be freed for the next pipeline"
    );

    // Oversized outputs on an already-canceled job must also be ignored so the
    // report still reaches `finish_runner_job` instead of returning 400.
    let oversized_canceled = seed(&base, &db, "group-cancel-oversized", "deploy").await;
    add_repo_secret(&db, &oversized_canceled, "DEPLOY_SECRET", secret).await;
    let oversized_next = oversized_canceled.next_job(&db).await;
    in_one_group(&db, &[&oversized_canceled, &oversized_next]).await;
    let oversized_attempt = oversized_canceled.begin(&base).await;
    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, oversized_canceled.pipeline_id)
            .await
            .unwrap()
    );
    let oversized_value = "x".repeat(rg_core::ci::MAX_JOB_OUTPUT_BYTES + 128);
    let oversized_status = oversized_canceled
        .report(
            &base,
            "finish",
            oversized_attempt,
            serde_json::json!({
                "status": "success",
                "exit_code": 0,
                "outputs": { "big": oversized_value },
            }),
        )
        .await;
    assert_eq!(oversized_status, StatusCode::CONFLICT);
    assert_eq!(waits_for(&db, &oversized_next).await, None);
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(&db, oversized_canceled.runner_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "online"
    );
}

/// Retrying an identical successful `POST .../finish` with non-empty `outputs`
/// after a lost HTTP response must return the same 200 OK and leave the stored
/// masked outputs and `environment_url` untouched even though the first finish
/// already cleared `mask_secrets_encrypted`.
#[tokio::test]
async fn retrying_a_successful_finish_with_outputs_is_idempotent_and_keeps_outputs() {
    let (base, db) = spawn_test_app_with_db().await;
    let secret = "retry-finish-secret-value";
    let job = seed(&base, &db, "finish-retry-outputs", "deploy").await;
    add_repo_secret(&db, &job, "DEPLOY_SECRET", secret).await;
    let attempt = job.begin(&base).await;

    let payload = serde_json::json!({
        "status": "success",
        "exit_code": 0,
        "outputs": {
            "token_out": format!("val={secret}"),
            rg_core::ci::ENVIRONMENT_URL: "https://app.example.com/release",
        },
    });
    let client = reqwest::Client::new();
    let url = format!(
        "{base}/api/v1/runners/{}/jobs/{}/finish",
        job.runner_id, job.job_id
    );

    let first = client
        .post(&url)
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"status": "ok"})
    );

    let after_first = job.job(&db).await;
    assert_eq!(after_first.status, "success");
    assert_eq!(after_first.exit_code, Some(0));
    assert_eq!(after_first.mask_secrets_encrypted, None);
    let stored_outputs: serde_json::Value =
        serde_json::from_str(after_first.outputs.as_deref().expect("stored outputs")).unwrap();
    assert_eq!(stored_outputs, serde_json::json!({"token_out": "val=***"}));
    assert_eq!(
        after_first.environment_url.as_deref(),
        Some("https://app.example.com/release")
    );

    // Repeat the exact same request after the first finish cleared the mask.
    let retry = client
        .post(&url)
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        retry.status(),
        StatusCode::OK,
        "retrying a successful finish with outputs must remain 200 OK"
    );
    assert_eq!(
        retry.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"status": "ok"})
    );

    let after_retry = job.job(&db).await;
    assert_eq!(after_retry.status, "success");
    assert_eq!(after_retry.exit_code, Some(0));
    assert_eq!(after_retry.outputs, after_first.outputs);
    assert_eq!(after_retry.environment_url, after_first.environment_url);
    assert_eq!(after_retry.finished_at, after_first.finished_at);
    assert_eq!(after_retry.mask_secrets_encrypted, None);
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(&db, job.runner_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "online"
    );
}

/// A live (`running`) job whose `mask_secrets_encrypted` snapshot is missing
/// must still fail closed with 500 on both `/finish` (with outputs) and
/// `/steps/{n}` (with log), rather than publishing unmasked text.
#[tokio::test]
async fn live_job_without_mask_snapshot_refuses_outputs_and_step_log_instead_of_publishing_unmasked(
) {
    let (base, db) = spawn_test_app_with_db().await;
    let secret = "live-missing-mask-secret";
    let job = seed(&base, &db, "live-no-mask", "deploy").await;
    add_repo_secret(&db, &job, "DEPLOY_SECRET", secret).await;
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job.job_id,
        &serde_json::json!([{ "name": "Deploy", "run": "deploy" }]).to_string(),
        &["Deploy".to_string()],
    )
    .await
    .unwrap();
    let attempt = job.begin(&base).await;

    // Simulate a live job whose mask snapshot is missing in the database.
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET mask_secrets_encrypted = NULL WHERE id = {}",
        job.job_id
    ))
    .await
    .unwrap();

    let finish_status = job
        .report(
            &base,
            "finish",
            attempt,
            serde_json::json!({
                "status": "success",
                "exit_code": 0,
                "outputs": {
                    "leak": format!("secret={secret}"),
                    rg_core::ci::ENVIRONMENT_URL: "https://leak.example.com",
                },
            }),
        )
        .await;
    assert_eq!(
        finish_status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "live job missing its mask snapshot must refuse outputs with 500"
    );
    let still_running = job.job(&db).await;
    assert_eq!(still_running.status, "running");
    assert_eq!(still_running.outputs, None);
    assert_eq!(still_running.environment_url, None);

    let step_status = job
        .report(
            &base,
            "steps/1",
            attempt,
            serde_json::json!({
                "status": "success",
                "conclusion": "success",
                "exit_code": 0,
                "log": format!("step output {secret}"),
            }),
        )
        .await;
    assert_eq!(
        step_status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "live job missing its mask snapshot must refuse step logs with 500"
    );
    let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, job.job_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(step.log, None);
}

/// After cancellation clears `mask_secrets_encrypted`, every other late report
/// from the runner (step log/summary, live log, final replace log, append log,
/// artifact staging/publish, cache save/restore) must answer 409 Conflict,
/// never 500, and must not mutate job state.
#[tokio::test]
async fn canceled_job_refuses_late_step_log_artifact_and_cache_reports_with_conflict() {
    let (base, db) = spawn_test_app_with_db().await;
    let secret = "post-cancel-other-routes-secret";
    let job = seed(&base, &db, "cancel-other-routes", "deploy").await;
    add_repo_secret(&db, &job, "DEPLOY_SECRET", secret).await;
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job.job_id,
        &serde_json::json!([{ "name": "Deploy", "run": "deploy" }]).to_string(),
        &["Deploy".to_string()],
    )
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET cache_key = 'deploy-cache', cache_paths = '[\"out\"]', \
         artifacts = '{{\"name\":\"bundle\",\"paths\":[\"out\"]}}' WHERE id = {}",
        job.job_id
    ))
    .await
    .unwrap();
    let attempt = job.begin(&base).await;
    assert!(job.job(&db).await.mask_secrets_encrypted.is_some());

    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, job.pipeline_id)
            .await
            .unwrap()
    );
    assert_eq!(job.job(&db).await.mask_secrets_encrypted, None);

    let client = reqwest::Client::new();
    let attempt_str = attempt.to_string();
    let job_url = |suffix: &str| {
        format!(
            "{base}/api/v1/runners/{}/jobs/{}/{suffix}",
            job.runner_id, job.job_id
        )
    };

    // 1. Step report with log / $GITHUB_STEP_SUMMARY payload.
    let step_status = job
        .report(
            &base,
            "steps/1",
            attempt,
            serde_json::json!({
                "status": "success",
                "conclusion": "success",
                "exit_code": 0,
                "log": format!("## Summary\nleaked={secret}"),
            }),
        )
        .await;
    assert_eq!(
        step_status,
        StatusCode::CONFLICT,
        "late step report with log/summary on canceled job must answer 409, not 500"
    );
    let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, job.job_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(step.log, None);

    // 2. Live log piece.
    let live_log = client
        .post(job_url("log"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .header(rg_http::api::runners::LIVE_LOG_SEQ_HEADER, "0")
        .body(format!("live {secret}"))
        .send()
        .await
        .unwrap();
    assert_eq!(live_log.status(), StatusCode::CONFLICT);

    // 3. Whole replace log.
    let replace_log = client
        .post(job_url("log"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .header("x-job-log-mode", "replace")
        .body(format!("final {secret}"))
        .send()
        .await
        .unwrap();
    assert_eq!(replace_log.status(), StatusCode::CONFLICT);

    // 4. Legacy / exit append log (no replace header).
    let append_log = client
        .post(job_url("log"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .body(format!("interrupted {secret}"))
        .send()
        .await
        .unwrap();
    assert_eq!(append_log.status(), StatusCode::CONFLICT);

    // 5. Artifact staging and publish.
    let stage_artifact = client
        .put(job_url("artifacts/staging"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .body(vec![1_u8, 2, 3, 4])
        .send()
        .await
        .unwrap();
    assert_eq!(stage_artifact.status(), StatusCode::CONFLICT);

    let publish_artifact = client
        .post(job_url("artifacts"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .json(&serde_json::json!({
            "name": "bundle",
            "file_path": "/tmp/never-staged.tar",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(publish_artifact.status(), StatusCode::CONFLICT);

    // 6. Cache upload and download.
    let upload_cache = client
        .put(job_url("cache"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .header("x-cache-key", "deploy-cache")
        .body(vec![1_u8, 2, 3, 4])
        .send()
        .await
        .unwrap();
    assert_eq!(upload_cache.status(), StatusCode::CONFLICT);

    let download_cache = client
        .get(job_url("cache"))
        .bearer_auth(&job.token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt_str)
        .header("x-cache-key", "deploy-cache")
        .send()
        .await
        .unwrap();
    assert_eq!(download_cache.status(), StatusCode::CONFLICT);

    let final_job = job.job(&db).await;
    assert_eq!(final_job.status, "canceled");
    assert_eq!(final_job.mask_secrets_encrypted, None);
}
