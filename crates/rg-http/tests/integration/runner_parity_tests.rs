//! card_787f94d4f679: a job reads the same whichever runner executed it.
//!
//! The embedded runner marks the pipeline, the stage and the job `running` as
//! it starts them, stamps their start, and settles a job that failed as
//! `failed`. A job of an external runner that failed was stored as `failure` —
//! the pipeline page drew it as a job that never ran — and its pipeline stayed
//! `pending` with no start while its jobs were running.

use axum::http::StatusCode;
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, Set};

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

struct Seeded {
    owner: String,
    owner_token: String,
    runner_id: i64,
    runner_token: String,
    pipeline_id: i64,
    stage_id: i64,
    jobs: Vec<i64>,
}

/// A pipeline of one stage that holds `jobs` jobs, and a runner for it.
async fn seed(base: &str, db: &rg_db::DatabaseConnection, suffix: &str, jobs: usize) -> Seeded {
    let owner = format!("parity-{suffix}");
    let (owner_token, _) = register_full(base, &owner, &format!("{owner}@example.test")).await;
    let repo_id = create_repo(base, &owner_token, &owner).await;
    let (runner, runner_token) =
        rg_db::ops::runner_ops::register_runner(db, None, repo_id, &owner, "[]", None, None, None)
            .await
            .unwrap();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for number in 0..jobs {
        let job = rg_db::ops::pipeline_ops::create_job(
            db,
            stage.id,
            &format!("job-{number}"),
            "exit 1",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        ids.push(job.id);
    }
    Seeded {
        owner,
        owner_token,
        runner_id: runner.id,
        runner_token,
        pipeline_id: pipeline.id,
        stage_id: stage.id,
        jobs: ids,
    }
}

impl Seeded {
    async fn poll(&self, base: &str) -> i64 {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/runners/{}/jobs/poll?timeout=30",
                self.runner_id
            ))
            .bearer_auth(&self.runner_token)
            .header("x-plombir-git-runner-protocol", "8")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<serde_json::Value>().await.unwrap()["job_id"]
            .as_i64()
            .unwrap()
    }

    async fn report(&self, base: &str, job_id: i64, path: &str, body: serde_json::Value) {
        let response = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/{path}",
                self.runner_id
            ))
            .bearer_auth(&self.runner_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }

    /// The pipeline as its page reads it.
    async fn page(&self, base: &str) -> serde_json::Value {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/repos/{0}/{0}/pipelines/{1}",
                self.owner, self.pipeline_id
            ))
            .bearer_auth(&self.owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<serde_json::Value>().await.unwrap()["pipeline"].clone()
    }
}

/// Every runner released so far reports `failure`, so the server is where the
/// two spellings become one.
#[tokio::test]
async fn a_job_that_failed_reads_failed_whichever_way_its_runner_spells_it() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "spelling", 2).await;

    for reported in ["failure", "failed"] {
        let job_id = seeded.poll(&base).await;
        seeded
            .report(&base, job_id, "start", serde_json::json!({}))
            .await;
        // Twice: a runner that did not hear the answer reports again.
        for _ in 0..2 {
            seeded
                .report(
                    &base,
                    job_id,
                    "finish",
                    serde_json::json!({ "status": reported, "exit_code": 1 }),
                )
                .await;
        }
        let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "failed", "reported as `{reported}`");
    }
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pipeline.status, "failed");
}

#[tokio::test]
async fn a_pipeline_an_external_runner_executes_is_running_since_its_first_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "started", 2).await;
    let graph = || async {
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
            .await
            .unwrap()
            .unwrap();
        let stage = rg_db::ops::pipeline_ops::get_stage_by_id(&db, seeded.stage_id)
            .await
            .unwrap()
            .unwrap();
        (
            (pipeline.status, stage.status),
            (pipeline.started_at, stage.started_at),
        )
    };

    let first = seeded.poll(&base).await;
    assert_eq!(first, seeded.jobs[0]);
    let (statuses, started) = graph().await;
    assert_eq!(statuses, ("pending".into(), "pending".into()));
    assert_eq!(started, (None, None), "a job only assigned has not started");

    seeded
        .report(&base, first, "start", serde_json::json!({}))
        .await;
    let (statuses, started) = graph().await;
    assert_eq!(statuses, ("running".into(), "running".into()));
    assert!(started.0.is_some() && started.1.is_some(), "{started:?}");
    let page = seeded.page(&base).await;
    assert_eq!(page["status"], "running", "{page}");
    assert!(page["started_at"].is_string(), "{page}");

    // The second job starts later; the pipeline did not.
    seeded
        .report(
            &base,
            first,
            "finish",
            serde_json::json!({ "status": "success", "exit_code": 0 }),
        )
        .await;
    let second = seeded.poll(&base).await;
    seeded
        .report(&base, second, "start", serde_json::json!({}))
        .await;
    let (statuses, started_again) = graph().await;
    assert_eq!(statuses, ("running".into(), "running".into()));
    assert_eq!(started_again, started);

    seeded
        .report(
            &base,
            second,
            "finish",
            serde_json::json!({ "status": "success", "exit_code": 0 }),
        )
        .await;
    let (statuses, _) = graph().await;
    assert_eq!(statuses, ("success".into(), "success".into()));
}

/// A job as a server before this version stored it: `failure`, finished an
/// hour ago, with its log.
async fn failed_the_old_way(
    base: &str,
    db: &rg_db::DatabaseConnection,
    seeded: &Seeded,
) -> rg_db::entities::pipeline_job::Model {
    let job_id = seeded.poll(base).await;
    seeded
        .report(base, job_id, "start", serde_json::json!({}))
        .await;
    rg_db::ops::pipeline_ops::update_job_log(db, job_id, "exit 1\n")
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::get_job(db, job_id)
        .await
        .unwrap()
        .unwrap();
    let mut job: rg_db::entities::pipeline_job::ActiveModel = job.into();
    job.status = Set("failure".into());
    job.exit_code = Set(Some(1));
    job.finished_at = Set(Some(
        chrono::DateTime::from_timestamp(1_700_000_000, 0)
            .unwrap()
            .naive_utc(),
    ));
    job.update(db).await.unwrap()
}

/// W5B-R1: the answer to a finish was lost, the server was upgraded, and the
/// runner reports the same finish again.
#[tokio::test]
async fn a_finish_an_older_server_recorded_is_accepted_when_it_is_repeated() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "old-finish", 1).await;
    let recorded = failed_the_old_way(&base, &db, &seeded).await;

    for reported in ["failure", "failed"] {
        seeded
            .report(
                &base,
                recorded.id,
                "finish",
                serde_json::json!({ "status": reported, "exit_code": 1 }),
            )
            .await;
        let job = rg_db::ops::pipeline_ops::get_job(&db, recorded.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "failed");
        assert_eq!(job.finished_at, recorded.finished_at, "it ended once");
        assert_eq!(job.log, recorded.log);
        assert_eq!(job.runner_id, recorded.runner_id);
    }
    // What the job really ended as still holds against another answer.
    let other = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{}/finish",
            seeded.runner_id, recorded.id
        ))
        .bearer_auth(&seeded.runner_token)
        .json(&serde_json::json!({ "status": "success", "exit_code": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::CONFLICT);
}

/// W5B-R1: what older servers stored reads like the rest after the upgrade.
/// `failure` stays the word for a *step* that failed.
#[tokio::test]
async fn an_upgrade_spells_the_failed_jobs_of_older_servers_like_the_rest() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "old-rows", 2).await;
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        seeded.jobs[0],
        r#"[{"name":"Build","run":"exit 1"}]"#,
        &["Build".to_string()],
    )
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'failure' WHERE id = {}",
        seeded.jobs[0]
    ))
    .await
    .unwrap();
    db.execute_unprepared("UPDATE pipeline_job_steps SET status = 'failure'")
        .await
        .unwrap();

    // As an upgrade cut off before the migration was recorded: it runs again.
    for _ in 0..2 {
        db.execute_unprepared(
            "DELETE FROM seaql_migrations WHERE version LIKE 'm20261226_000010_%'",
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let mut statuses = Vec::new();
        for job_id in &seeded.jobs {
            statuses.push(
                rg_db::ops::pipeline_ops::get_job(&db, *job_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
            );
        }
        assert_eq!(statuses, ["failed", "pending"]);
        let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, seeded.jobs[0], 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(step.status, "failure");
    }
}

impl Seeded {
    /// Upload a part of the job's log: a numbered live piece, or the whole
    /// final log.
    async fn upload(&self, base: &str, job_id: i64, header: (&str, &str), text: &str) {
        let response = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/log",
                self.runner_id
            ))
            .bearer_auth(&self.runner_token)
            .header(header.0, header.1)
            .body(text.to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{text:?}");
    }

    /// The job's log as its page reads it.
    async fn log(&self, base: &str, job_id: i64) -> String {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/repos/{0}/{0}/pipelines/{1}/jobs/{job_id}/log",
                self.owner, self.pipeline_id
            ))
            .bearer_auth(&self.owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<serde_json::Value>().await.unwrap()["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

/// W5B-R2 over the runner's own routes: a runner that is stopped hands the job
/// it names back, and the next run of the job shows what the first one had
/// printed.
#[tokio::test]
async fn a_job_an_external_runner_handed_back_keeps_the_log_it_had() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "kept-log", 1).await;
    let job_id = seeded.jobs[0];
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job_id,
        r#"[{"name":"Build","run":"make"}]"#,
        &["Build".to_string()],
    )
    .await
    .unwrap();
    let run = |text: &'static str| {
        let (seeded, base) = (&seeded, &base);
        async move {
            assert_eq!(seeded.poll(base).await, job_id);
            seeded
                .report(base, job_id, "start", serde_json::json!({}))
                .await;
            seeded
                .upload(
                    base,
                    job_id,
                    ("x-job-log-seq", "0"),
                    &format!("live {text}\n"),
                )
                .await;
            seeded
                .report(
                    base,
                    job_id,
                    "steps/1",
                    serde_json::json!({
                        "status": "success",
                        "conclusion": "success",
                        "exit_code": 0,
                        "log": format!("step {text}"),
                    }),
                )
                .await;
        }
    };

    run("one").await;
    let read_so_far = seeded.log(&base, job_id).await;
    assert_eq!(read_so_far, "live one\n");
    // A start whose answer was lost is sent again; it is not another run.
    seeded
        .report(&base, job_id, "start", serde_json::json!({}))
        .await;
    let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, job_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(step.log.as_deref(), Some("step one"), "a repeated start");
    let stopped = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/deregister",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header("x-plombir-git-runner-jobs", format!("{job_id}/1"))
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);

    run("two").await;
    let live = seeded.log(&base, job_id).await;
    assert!(live.starts_with(&read_so_far), "{live:?}");
    assert!(live.contains("step one"), "{live:?}");
    assert!(live.contains("ttempt 1 was interrupted"), "{live:?}");
    assert!(live.ends_with("live two\n"), "{live:?}");

    seeded
        .upload(&base, job_id, ("x-job-log-mode", "replace"), "all of two")
        .await;
    seeded
        .report(
            &base,
            job_id,
            "finish",
            serde_json::json!({ "status": "success", "exit_code": 0 }),
        )
        .await;
    let log = seeded.log(&base, job_id).await;
    assert!(log.starts_with(&read_so_far), "{log:?}");
    assert!(log.contains("step one"), "{log:?}");
    assert!(log.ends_with("all of two"), "{log:?}");
    assert!(!log.contains("live two"), "{log:?}");
}
