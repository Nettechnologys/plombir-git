//! card_c8b3fa9f0ebc: the step model on the runner API.
//!
//! A job translated from an Actions workflow runs its steps one by one, and an
//! external runner reports each of them. A runner built before the step model
//! would read such a job through the fields it knows — the flat `script` — and
//! run it as one program with every step's policy gone, so it is never handed
//! one: it is told why, and the job waits for a runner that can run it.

use axum::http::StatusCode;

use crate::common::{
    register_full, spawn_test_app_with_db, spawn_test_app_with_overrides, StateOverrides,
};

struct Seeded {
    owner: String,
    owner_token: String,
    runner_id: i64,
    runner_token: String,
    pipeline_id: i64,
    stage_id: i64,
}

async fn seed(base: &str, db: &rg_db::DatabaseConnection, suffix: &str) -> Seeded {
    let client = reqwest::Client::new();
    let owner = format!("steps-{suffix}");
    let (owner_token, _) = register_full(base, &owner, &format!("{owner}@example.test")).await;
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": owner, "is_private": true }))
        .send()
        .await
        .expect("create repository");
    assert_eq!(created.status(), StatusCode::CREATED);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        db,
        repo_id,
        &format!("runner-{suffix}"),
        r#"["linux"]"#,
        None,
        None,
        None,
    )
    .await
    .expect("register runner");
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
    Seeded {
        owner,
        owner_token,
        runner_id: runner.id,
        runner_token,
        pipeline_id: pipeline.id,
        stage_id: stage.id,
    }
}

/// A job; one of steps when `steps` names them.
async fn job(db: &rg_db::DatabaseConnection, stage_id: i64, name: &str, steps: &[&str]) -> i64 {
    let job = rg_db::ops::pipeline_ops::create_job(
        db,
        stage_id,
        name,
        "echo flat",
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
    if !steps.is_empty() {
        let specs = steps
            .iter()
            .map(|name| serde_json::json!({ "name": name, "run": format!("echo {name}") }))
            .collect::<Vec<_>>();
        rg_db::ops::pipeline_step_ops::create_job_steps(
            db,
            job.id,
            &serde_json::to_string(&specs).unwrap(),
            &steps
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    }
    job.id
}

async fn poll(base: &str, seeded: &Seeded, protocol: Option<&str>) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/runners/{}/jobs/poll?timeout=1",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token);
    if let Some(protocol) = protocol {
        request = request.header(rg_core::ci::RUNNER_PROTOCOL_HEADER, protocol);
    }
    request.send().await.expect("poll")
}

#[tokio::test]
async fn a_runner_that_does_not_run_steps_is_refused_a_job_of_steps_by_name() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "refused").await;
    let job_id = job(&db, seeded.stage_id, "build", &["Compile", "Test"]).await;

    for protocol in [None, Some("1"), Some("not-a-number")] {
        let response = poll(&base, &seeded, protocol).await;
        assert_eq!(
            response.status(),
            StatusCode::UPGRADE_REQUIRED,
            "{protocol:?}"
        );
        let body = response.json::<serde_json::Value>().await.unwrap();
        let error = body["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(&format!("job #{job_id}"))
                && error.contains("Upgrade plombir-git-runner"),
            "the refusal names the job and the remedy: {body}"
        );
        let stored = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.status.as_str(), stored.runner_id),
            ("pending", None)
        );
    }

    let response = poll(&base, &seeded, Some("2")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(job_id));
    assert_eq!(
        body["steps"].as_array().map(|steps| steps
            .iter()
            .map(|step| step["name"].clone())
            .collect::<Vec<_>>()),
        Some(vec![
            serde_json::json!("Compile"),
            serde_json::json!("Test")
        ])
    );
}

/// The refusal is about jobs of steps only: a runner too old for them keeps
/// taking every native job it can run.
#[tokio::test]
async fn an_old_runner_still_takes_the_native_jobs() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "native").await;
    job(&db, seeded.stage_id, "stepped", &["One"]).await;
    let native = job(&db, seeded.stage_id, "native", &[]).await;

    let response = poll(&base, &seeded, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(native));
    assert!(body["steps"].is_null(), "{body}");
}

#[tokio::test]
async fn step_reports_land_while_the_job_runs_masked_and_show_on_the_job_page() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "reports").await;
    let job_id = job(
        &db,
        seeded.stage_id,
        "build",
        &["Compile", "Test", "Deploy"],
    )
    .await;
    let polled = poll(&base, &seeded, Some("2"))
        .await
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let job_token = polled["variables"]["CI_JOB_TOKEN"]
        .as_str()
        .expect("the job carries a token")
        .to_string();
    let client = reqwest::Client::new();
    let runner = |path: &str| {
        format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/{path}",
            seeded.runner_id
        )
    };
    let report = |number: usize, body: serde_json::Value| {
        client
            .post(runner(&format!("steps/{number}")))
            .bearer_auth(&seeded.runner_token)
            .json(&body)
            .send()
    };

    // Before `start` the job is assigned, not running: nothing is recorded.
    let early = report(1, serde_json::json!({ "status": "running" }))
        .await
        .unwrap();
    assert_eq!(early.status(), StatusCode::CONFLICT);

    let started = client
        .post(runner("start"))
        .bearer_auth(&seeded.runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);

    for (number, body, expected) in [
        (
            1,
            serde_json::json!({ "status": "running" }),
            StatusCode::OK,
        ),
        (
            1,
            serde_json::json!({
                "status": "success",
                "conclusion": "success",
                "exit_code": 0,
                "log": format!("compiled with {job_token}\n"),
            }),
            StatusCode::OK,
        ),
        (
            2,
            serde_json::json!({ "status": "failure", "conclusion": "success", "exit_code": 1, "log": "flaky\n" }),
            StatusCode::OK,
        ),
        (
            3,
            serde_json::json!({ "status": "running" }),
            StatusCode::OK,
        ),
        (
            2,
            serde_json::json!({ "status": "done" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            2,
            serde_json::json!({ "status": "failure" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            9,
            serde_json::json!({ "status": "running" }),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = report(number, body.clone()).await.unwrap();
        assert_eq!(response.status(), expected, "step {number} {body}");
    }

    let compile = rg_db::ops::pipeline_step_ops::find_job_step(&db, job_id, 1)
        .await
        .unwrap()
        .unwrap();
    let log = compile.log.unwrap_or_default();
    assert!(log.contains("compiled with"), "{log}");
    assert!(
        !log.contains(&job_token),
        "a step log is masked like the job log: {log}"
    );

    // The job is canceled while step 3 runs: the job page does not keep
    // calling it running.
    rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, seeded.pipeline_id)
        .await
        .unwrap();
    let late = report(
        3,
        serde_json::json!({ "status": "success", "conclusion": "success" }),
    )
    .await
    .unwrap();
    assert_eq!(
        late.status(),
        StatusCode::CONFLICT,
        "a canceled job takes no reports"
    );

    let detail = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{owner}/pipelines/{}",
            seeded.pipeline_id,
            owner = seeded.owner
        ))
        .bearer_auth(&seeded.owner_token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let steps = &detail["stages"][0]["jobs"][0]["steps"];
    let summary = steps
        .as_array()
        .expect("the job lists its steps")
        .iter()
        .map(|step| {
            (
                step["number"].as_i64().unwrap(),
                step["status"].as_str().unwrap().to_string(),
                step["conclusion"].as_str().map(str::to_string),
                step["has_log"].as_bool().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        [
            (1, "success".into(), Some("success".into()), true),
            (2, "failure".into(), Some("success".into()), true),
            (3, "cancelled".into(), None, false),
        ],
        "{detail}"
    );

    let step_log = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{owner}/pipelines/{}/jobs/{job_id}/steps/1/log",
            seeded.pipeline_id,
            owner = seeded.owner
        ))
        .bearer_auth(&seeded.owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(step_log.status(), StatusCode::OK);
    let step_log = step_log.json::<serde_json::Value>().await.unwrap();
    assert!(step_log["content"]
        .as_str()
        .unwrap()
        .contains("compiled with"));
    let missing = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{owner}/pipelines/{}/jobs/{job_id}/steps/9/log",
            seeded.pipeline_id,
            owner = seeded.owner
        ))
        .bearer_auth(&seeded.owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

/// card_b83c129ccf81: a job that ended leaves no step running or waiting,
/// however it ended. The step it was stopped in is `cancelled` and has an end,
/// those it never got to are `skipped`, and what a step reported stays. In the
/// database as on the page: a step left `running` there had no end at all.
///
/// The rows an older server left are shown the same way.
#[tokio::test]
async fn a_job_that_ended_leaves_no_step_open() {
    use rg_db::ops::{pipeline_ops, pipeline_step_ops};

    let (base, db) = spawn_test_app_with_db().await;
    for ending in ["canceled", "lost", "finished", "never-run", "older"] {
        let seeded = seed(&base, &db, ending).await;
        let job_id = job(
            &db,
            seeded.stage_id,
            "build",
            &["Compile", "Test", "Pack", "Ship"],
        )
        .await;
        let now = chrono::Utc::now().naive_utc();
        if ending == "never-run" {
            pipeline_ops::update_job_result(&db, job_id, "skipped", None, None, None, Some(now))
                .await
                .unwrap();
        } else {
            let answer = poll(&base, &seeded, Some("2")).await;
            assert_eq!(answer.status(), StatusCode::OK, "{ending}");
            let client = reqwest::Client::new();
            let done =
                serde_json::json!({ "status": "success", "conclusion": "success", "exit_code": 0 });
            let running = serde_json::json!({ "status": "running" });
            for (path, body) in [
                ("start", serde_json::json!({})),
                ("steps/1", running.clone()),
                ("steps/1", done),
                ("steps/2", running),
            ] {
                let answer = client
                    .post(format!(
                        "{base}/api/v1/runners/{}/jobs/{job_id}/{path}",
                        seeded.runner_id
                    ))
                    .bearer_auth(&seeded.runner_token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(answer.status(), StatusCode::OK, "{ending}: {path}");
            }
        }
        let read = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
        match ending {
            "canceled" => {
                assert!(pipeline_ops::cancel_pipeline_chain(&db, seeded.pipeline_id)
                    .await
                    .unwrap());
            }
            "lost" => {
                assert!(pipeline_ops::fail_lost_job(&db, &read, "lost\n")
                    .await
                    .unwrap()
                    .is_some());
            }
            "finished" => {
                let finished = pipeline_ops::finish_runner_job(
                    &db,
                    seeded.runner_id,
                    &read,
                    "failed",
                    Some(1),
                    None,
                    Some(now),
                )
                .await
                .unwrap();
                assert!(finished.job_settled);
            }
            // What a server before this one wrote: the job, and not its steps.
            "older" => {
                use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
                let mut ended = read.into_active_model();
                ended.status = Set("canceled".to_string());
                ended.finished_at = Set(Some(now));
                ended.update(&db).await.unwrap();
            }
            _ => {}
        }

        let stopped = if ending == "never-run" {
            ["skipped", "skipped", "skipped", "skipped"]
        } else {
            ["success", "cancelled", "skipped", "skipped"]
        };
        if ending != "older" {
            let rows = pipeline_step_ops::list_step_summaries(&db, &[job_id])
                .await
                .unwrap();
            for (row, expected) in rows.iter().zip(stopped) {
                assert_eq!(row.status, expected, "{ending}: {rows:?}");
                assert_eq!(
                    row.started_at.is_some(),
                    row.finished_at.is_some(),
                    "{ending}: a step has an end exactly when it began: {rows:?}"
                );
            }
        }
        let shown = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/repos/{0}/{0}/pipelines/{1}",
                seeded.owner, seeded.pipeline_id
            ))
            .bearer_auth(&seeded.owner_token)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let steps = shown["stages"][0]["jobs"][0]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4, "{ending}: {shown}");
        for (step, expected) in steps.iter().zip(stopped) {
            assert_eq!(step["status"], expected, "{ending}: {shown}");
            assert_eq!(
                step["started_at"].is_string(),
                step["finished_at"].is_string(),
                "{ending}: {shown}"
            );
        }
    }
}

/// The whole loop with the real runner: it polls with the steps protocol,
/// runs each step in its own process, carries `$GITHUB_ENV` across, lets a
/// step fail under `continue-on-error`, and reports every step — so the job
/// page shows the same steps an embedded run would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_external_runner_runs_and_reports_each_step() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let owner = "steps-runner";
    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name":"steps","auto_init":true,"readme":"default"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let sha = client
        .get(format!("{base}/api/v1/repos/{owner}/steps/log"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        &sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let created_job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "build",
        "echo flat",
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
    // `rg-runner` lays a job's workspace out by job id, and every test
    // database numbers its first job `1`: a process-unique id keeps a sibling
    // test process out of this one's workspace (see `runner_cancel_tests`).
    let job_id = 2_000_000 + i64::from(std::process::id());
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET id = {job_id} WHERE id = {}",
        created_job.id
    ))
    .await
    .unwrap();
    let steps = serde_json::json!([
        { "name": "Set", "run": "echo SHARED=carried >> \"$GITHUB_ENV\"\nexport LEAKED=yes" },
        { "name": "Flaky", "run": "echo flaky; exit 7", "continue_on_error": true },
        { "name": "Read", "run": "echo \"shared=$SHARED leaked=${LEAKED:-no}\"" },
    ]);
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job_id,
        &steps.to_string(),
        &["Set".into(), "Flaky".into(), "Read".into()],
    )
    .await
    .unwrap();

    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        repo_id,
        "steps-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
        reqwest::Client::new(),
        base.clone(),
        runner.id,
        runner_token,
        rg_runner::JobLimits::default(),
        async {
            drop(stopped.await);
        },
        std::time::Duration::from_millis(200),
    ));

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let job = loop {
        let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
            break job;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the job never ended: {}",
            job.status
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(job.status, "success", "{:?}", job.log);
    let mut rows = Vec::new();
    for number in 1..=3 {
        let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, job_id, number)
            .await
            .unwrap()
            .unwrap();
        rows.push((step.status, step.conclusion, step.exit_code));
        if number == 3 {
            let log = step.log.unwrap_or_default();
            assert!(log.contains("shared=carried leaked=no"), "{log}");
        }
    }
    assert_eq!(
        rows,
        [
            ("success".to_string(), Some("success".to_string()), Some(0)),
            ("failure".to_string(), Some("success".to_string()), Some(7)),
            ("success".to_string(), Some("success".to_string()), Some(0)),
        ]
    );
    let log = job.log.unwrap_or_default();
    assert!(
        log.contains("▶ step 2/3: Flaky — failed, continued on error"),
        "{log}"
    );
}

/// card_5013aa8fca9e: a job of steps hands its resolved `outputs:` over with
/// its finish. The server masks them like a log before any job that needs
/// this one can read them, refuses more than a job may leave by size rather
/// than storing them cut, and takes a full MiB even when JSON escaping makes
/// the body six times that.
#[tokio::test]
async fn a_finished_job_leaves_its_outputs_masked_and_bounded() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "outputs").await;
    let job_id = job(&db, seeded.stage_id, "build", &["Version"]).await;
    rg_db::ops::pipeline_step_ops::set_job_context(
        &db,
        job_id,
        r#"{"needs":{},"outputs":{"version":"${{ steps.v.outputs.version }}"}}"#,
    )
    .await
    .unwrap();
    let polled = poll(&base, &seeded, Some("2"))
        .await
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(
        polled["outputs"],
        serde_json::json!({ "version": "${{ steps.v.outputs.version }}" }),
        "the runner is told what to resolve: {polled}"
    );
    assert_eq!(polled["needs"], serde_json::json!({}));
    let job_token = polled["variables"]["CI_JOB_TOKEN"]
        .as_str()
        .unwrap()
        .to_string();
    let client = reqwest::Client::new();
    let runner = |path: &str| {
        format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/{path}",
            seeded.runner_id
        )
    };
    let started = client
        .post(runner("start"))
        .bearer_auth(&seeded.runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);

    let finish = |outputs: serde_json::Value| {
        client
            .post(runner("finish"))
            .bearer_auth(&seeded.runner_token)
            .json(&serde_json::json!({ "status": "success", "exit_code": 0, "outputs": outputs }))
            .send()
    };
    let limit = rg_core::ci::MAX_JOB_OUTPUT_BYTES;
    let over = finish(serde_json::json!({ "big": "a".repeat(limit) }))
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::BAD_REQUEST);
    assert!(over.text().await.unwrap().contains("more than the 1048576"));
    let still = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still.status, "running", "a refused finish settles nothing");
    assert_eq!(still.outputs, None);

    // A control character travels as `\u0001`, six bytes of JSON for one of
    // output: the body is past Axum's 2 MiB default, the output within 1 MiB.
    let controls = "\u{1}".repeat(limit - 4096);
    let done = finish(serde_json::json!({
        "version": "1.2.3",
        "token": format!("t={job_token}"),
        "controls": controls,
    }))
    .await
    .unwrap();
    assert_eq!(
        done.status(),
        StatusCode::OK,
        "{}",
        done.text().await.unwrap_or_default()
    );
    let stored = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "success");
    let outputs: std::collections::BTreeMap<String, String> =
        serde_json::from_str(stored.outputs.as_deref().expect("outputs stored")).unwrap();
    assert_eq!(outputs["version"], "1.2.3");
    assert_eq!(outputs["controls"], controls);
    assert!(outputs["token"].starts_with("t="));
    assert!(
        !outputs["token"].contains(&job_token),
        "an output is masked like a log: {}",
        outputs["token"]
    );
}

/// An engine that skips every held job it is asked about, as the real one does
/// with a job that depends on a failed one.
struct SkippingEngine;

impl rg_core::ci::CiTrigger for SkippingEngine {
    fn has_ci_config(&self, _repo_path: &std::path::Path, _commit_sha: &str) -> bool {
        false
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        false
    }

    fn decide_deferred_condition<'a>(
        &'a self,
        db: &'a rg_db::DatabaseConnection,
        job: &'a rg_db::entities::pipeline_job::Model,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = anyhow::Result<Option<rg_db::entities::pipeline::Model>>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(rg_db::ops::pipeline_condition_ops::settle_held_job(
            db,
            job,
            "skipped",
            "Skipped\n",
        ))
    }

    fn trigger_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async { Ok(0) })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// card_e023d09c6342: the end of the last job that could run ends the pipeline.
/// What is left waits only to be skipped, one stage after another, and a runner
/// that stops after its job never asks again. The page shows those stages as
/// skipped, not as passed.
#[tokio::test]
async fn the_last_finish_skips_what_depended_on_the_failure() {
    use rg_db::ops::{pipeline_condition_ops, pipeline_ops};

    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        ci_engine: Some(std::sync::Arc::new(SkippingEngine)),
        ..StateOverrides::default()
    })
    .await;
    let seeded = seed(&base, &db, "chain").await;
    let broken = job(&db, seeded.stage_id, "broken", &["Break"]).await;
    let mut waiting = Vec::new();
    for (order, name) in [(1, "after"), (2, "last")] {
        let stage = pipeline_ops::create_stage(&db, seeded.pipeline_id, name, order)
            .await
            .unwrap();
        let held = pipeline_ops::create_job(
            &db,
            stage.id,
            name,
            "echo",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            Some(pipeline_ops::RUNS_AFTER_FAILURE_WHEN),
            None,
        )
        .await
        .unwrap();
        pipeline_condition_ops::set_deferred_condition(&db, held.id, "{}")
            .await
            .unwrap();
        waiting.push(held.id);
    }

    assert_eq!(
        poll(&base, &seeded, Some("2")).await.status(),
        StatusCode::OK
    );
    let client = reqwest::Client::new();
    let runner = |path: &str| {
        client
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{broken}/{path}",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
    };
    assert_eq!(
        runner("start").send().await.unwrap().status(),
        StatusCode::OK
    );
    let finished = runner("finish")
        .json(&serde_json::json!({ "status": "failed", "exit_code": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(finished.status(), StatusCode::OK);

    for id in waiting {
        let held = pipeline_ops::get_job(&db, id).await.unwrap().unwrap();
        assert_eq!(held.status, "skipped", "{}: {:?}", held.name, held.log);
    }
    let shown = client
        .get(format!(
            "{base}/api/v1/repos/{0}/{0}/pipelines/{1}",
            seeded.owner, seeded.pipeline_id
        ))
        .bearer_auth(&seeded.owner_token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(shown["pipeline"]["status"], "failed", "{shown}");
    let stages = shown["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| stage["stage"]["status"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(stages, ["failed", "skipped", "skipped"]);
}

/// The card's acceptance through the real external runner: job A writes
/// `version=1.2.3` to `$GITHUB_OUTPUT`, and job B, a stage later and needing
/// A, reads `${{ needs.A.outputs.version }}` in its step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_external_runner_hands_a_jobs_outputs_to_the_job_that_needs_it() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let owner = "outputs-runner";
    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name":"outputs","auto_init":true,"readme":"default"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let sha = client
        .get(format!("{base}/api/v1/repos/{owner}/outputs/log"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        &sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    // Process-unique ids keep a sibling test process out of these jobs'
    // workspaces (see `the_external_runner_runs_and_reports_each_step`).
    let base_id = 3_000_000 + 2 * i64::from(std::process::id());
    let mut ids = Vec::new();
    for (position, (name, steps, context)) in [
        (
            "A",
            serde_json::json!([{ "name": "Version", "id": "v", "run": "echo version=1.2.3 >> \"$GITHUB_OUTPUT\"" }]),
            serde_json::json!({ "outputs": { "version": "${{ steps.v.outputs.version }}" } }),
        ),
        (
            "B",
            serde_json::json!([{ "name": "Use", "run": "echo \"got=${{ needs.A.outputs.version }} result=${{ needs.A.result }}\"" }]),
            serde_json::json!({ "needs": { "A": "A" } }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, name, position as i32)
            .await
            .unwrap();
        let created = rg_db::ops::pipeline_ops::create_job(
            &db, stage.id, name, "echo flat", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .unwrap();
        let job_id = base_id + position as i64;
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET id = {job_id} WHERE id = {}",
            created.id
        ))
        .await
        .unwrap();
        rg_db::ops::pipeline_step_ops::create_job_steps(
            &db,
            job_id,
            &steps.to_string(),
            &[steps[0]["name"].as_str().unwrap().to_string()],
        )
        .await
        .unwrap();
        rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
            .await
            .unwrap();
        ids.push(job_id);
    }

    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        repo_id,
        "outputs-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
        reqwest::Client::new(),
        base.clone(),
        runner.id,
        runner_token,
        rg_runner::JobLimits::default(),
        async {
            drop(stopped.await);
        },
        std::time::Duration::from_millis(200),
    ));

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    let b = loop {
        let b = rg_db::ops::pipeline_ops::get_job(&db, ids[1])
            .await
            .unwrap()
            .unwrap();
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&b.status) {
            break b;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job B never ended: {}",
            b.status
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .unwrap()
        .unwrap();

    let a = rg_db::ops::pipeline_ops::get_job(&db, ids[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.status, "success", "{:?}", a.log);
    assert_eq!(a.outputs.as_deref(), Some(r#"{"version":"1.2.3"}"#));
    assert_eq!(b.status, "success", "{:?}", b.log);
    let used = rg_db::ops::pipeline_step_ops::find_job_step(&db, ids[1], 1)
        .await
        .unwrap()
        .unwrap();
    let log = used.log.unwrap_or_default();
    assert!(log.contains("got=1.2.3 result=success"), "{log}");
}

/// card_5e09bc40b020's acceptance on the external runner: a variant's
/// `working-directory: ${{ matrix.dir }}`, stored as `${MATRIX_DIR}` beside
/// the variant's `MATRIX_DIR`, runs the step in that variant's directory, and
/// `${{ inputs.dir }}` that became `../..` is refused by name — the runner
/// hands no shell this field, so it is the one that reads the value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_external_runner_reads_a_working_directory_from_the_jobs_variables() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let owner = "directory-runner";
    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name":"directory","auto_init":true,"readme":"default"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let sha = client
        .get(format!("{base}/api/v1/repos/{owner}/directory/log"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        &sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .unwrap();
    // Process-unique ids keep a sibling test process out of these jobs'
    // workspaces (see `the_external_runner_runs_and_reports_each_step`).
    let base_id = 30_000_000 + 3 * i64::from(std::process::id());
    let in_variant = serde_json::json!([
        { "name": "Make", "run": "mkdir -p a b" },
        {
            "name": "Where",
            "run": "echo \"in=[$(basename \"$PWD\")]\"",
            "working_directory": "${MATRIX_DIR}",
        },
    ]);
    let climbing = serde_json::json!([
        { "name": "Climb", "run": "pwd", "working_directory": "${INPUT_DIR}" },
    ]);
    let mut ids = Vec::new();
    for (position, (name, steps, variables)) in [
        (
            "test [dir=a]",
            &in_variant,
            r#"{"MATRIX_DIR":"a","dir":"a"}"#,
        ),
        (
            "test [dir=b]",
            &in_variant,
            r#"{"MATRIX_DIR":"b","dir":"b"}"#,
        ),
        ("climb", &climbing, r#"{"INPUT_DIR":"../.."}"#),
    ]
    .into_iter()
    .enumerate()
    {
        let created = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            name,
            "echo flat",
            None,
            None,
            Some(variables),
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
        let job_id = base_id + position as i64;
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET id = {job_id} WHERE id = {}",
            created.id
        ))
        .await
        .unwrap();
        let names = steps
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        rg_db::ops::pipeline_step_ops::create_job_steps(&db, job_id, &steps.to_string(), &names)
            .await
            .unwrap();
        ids.push(job_id);
    }

    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        repo_id,
        "directory-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
        reqwest::Client::new(),
        base.clone(),
        runner.id,
        runner_token,
        rg_runner::JobLimits::default(),
        async {
            drop(stopped.await);
        },
        std::time::Duration::from_millis(200),
    ));

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    let mut finished = Vec::new();
    for &job_id in &ids {
        let job = loop {
            let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
                .await
                .unwrap()
                .unwrap();
            if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
                break job;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "job {} never ended: {}",
                job.name,
                job.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        finished.push(job);
    }
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .unwrap()
        .unwrap();

    for (position, dir) in [(0, "a"), (1, "b")] {
        assert_eq!(
            finished[position].status, "success",
            "{:?}",
            finished[position].log
        );
        let log = rg_db::ops::pipeline_step_ops::find_job_step(&db, ids[position], 2)
            .await
            .unwrap()
            .unwrap()
            .log
            .unwrap_or_default();
        assert!(log.contains(&format!("in=[{dir}]")), "{dir}: {log}");
    }
    assert_eq!(finished[2].status, "failed", "{:?}", finished[2].log);
    let log = rg_db::ops::pipeline_step_ops::find_job_step(&db, ids[2], 1)
        .await
        .unwrap()
        .unwrap()
        .log
        .unwrap_or_default();
    assert!(
        log.contains("working-directory `../..` must stay inside the workspace"),
        "{log}"
    );
}

/// card_201c1acaec2e on the external runner: `${DEPLOY_KEY}` typed into the
/// dispatch form, or left by an earlier step as an output, is text there too.
/// The first comes over the wire the way the server stores such an input
/// (`rg_ci`, `a_dispatch_input_that_spells_a_secret_stays_text`) — in a form
/// a runner of any protocol reads back as the text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_external_runner_reads_event_data_as_text() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let owner = "text-runner";
    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name":"text","auto_init":true,"readme":"default"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let stored = client
        .put(format!(
            "{base}/api/v1/repos/{owner}/text/actions/secrets/DEPLOY_KEY"
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "value": "s3cr3t-value" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), StatusCode::CREATED);
    let sha = client
        .get(format!("{base}/api/v1/repos/{owner}/text/log"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        &sha,
        "refs/heads/main",
        rg_core::ci::WORKFLOW_DISPATCH_EVENT,
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let typed = "${PLOMBIR_GIT_DOLLAR}{DEPLOY_KEY}";
    let variables = serde_json::json!({
        "PLOMBIR_GIT_DOLLAR": "$",
        "INPUT_TARGET": typed,
        "JOB": typed,
    });
    let created_job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "ship",
        "echo flat",
        None,
        None,
        Some(&variables.to_string()),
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
    // Process-unique, as in `the_external_runner_runs_and_reports_each_step`.
    let job_id = 40_000_000 + i64::from(std::process::id());
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET id = {job_id} WHERE id = {}",
        created_job.id
    ))
    .await
    .unwrap();
    // The comparison is the shell's: the log hides a secret's value.
    let steps = serde_json::json!([
        {
            "name": "Title",
            "id": "t",
            "run": "echo 'title=${DEPLOY_KEY}' >> \"$GITHUB_OUTPUT\"",
        },
        {
            "name": "Read",
            "run": "want='${DEPLOY_KEY}'\n\
                    [ \"$KEY\" = s3cr3t-value ] || echo 'WRONG KEY'\n\
                    [ \"$INPUT_TARGET\" = \"$want\" ] || echo 'WRONG INPUT_TARGET'\n\
                    [ \"$JOB\" = \"$want\" ] || echo 'WRONG JOB'\n\
                    [ \"$STEP\" = \"$want\" ] || echo 'WRONG STEP'\n\
                    [ \"$TITLE\" = \"$want\" ] || echo 'WRONG TITLE'\n\
                    echo checked",
            "env": {
                "KEY": "${DEPLOY_KEY}",
                "STEP": typed,
                "TITLE": "${{ steps.t.outputs.title }}",
            },
            "secrets": ["DEPLOY_KEY"],
        },
    ]);
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job_id,
        &steps.to_string(),
        &["Title".into(), "Read".into()],
    )
    .await
    .unwrap();
    rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, r#"{"secrets":["DEPLOY_KEY"]}"#)
        .await
        .unwrap();

    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        repo_id,
        "text-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
        reqwest::Client::new(),
        base.clone(),
        runner.id,
        runner_token,
        rg_runner::JobLimits::default(),
        async {
            drop(stopped.await);
        },
        std::time::Duration::from_millis(200),
    ));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    let job = loop {
        let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status) {
            break job;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the job never ended: {}",
            job.status
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "success", "{:?}", job.log);
    let log = rg_db::ops::pipeline_step_ops::find_job_step(&db, job_id, 2)
        .await
        .unwrap()
        .unwrap()
        .log
        .unwrap_or_default();
    assert!(log.contains("checked") && !log.contains("WRONG"), "{log}");
}

/// card_bc6676ec0ae3: a job's `services:` travel to the runner with the job,
/// and a runner that runs steps but does not start services — protocol 2 — is
/// refused such a job by name instead of running its steps against a
/// `postgres` that is not there.
#[tokio::test]
async fn a_job_with_services_goes_only_to_a_runner_that_starts_them() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "services").await;
    let job_id = job(&db, seeded.stage_id, "integration", &["Query"]).await;
    let context = serde_json::json!({
        "services": [{
            "key": "postgres",
            "image": "postgres:16",
            "env": {"POSTGRES_PASSWORD": "${PG_PASSWORD}"},
            "health": ["--health-cmd=pg_isready"],
        }],
    });
    rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
        .await
        .unwrap();

    let response = poll(&base, &seeded, Some("2")).await;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    let body = response.json::<serde_json::Value>().await.unwrap();
    let error = body["error"].as_str().unwrap_or_default();
    assert!(
        error.contains(&format!("job #{job_id}")) && error.contains("services"),
        "the refusal names the job and what it needs: {body}"
    );
    let stored = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.status.as_str(), stored.runner_id),
        ("pending", None),
        "a refused job stays for a runner that can run it"
    );

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::SERVICES_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(job_id));
    assert_eq!(body["services"], context["services"], "{body}");
}

/// card_e42a6d0af271: an Actions job is given only the secrets it names, the
/// runner is told which they are, and a runner that would hand them to every
/// step — protocol 3 — is refused the job by name. A job that names none goes
/// to that runner with no secret at all.
#[tokio::test]
async fn an_actions_job_is_given_only_the_secrets_it_names() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "secrets").await;
    for (name, value) in [("ALPHA", "alpha-value"), ("BRAVO", "bravo-value")] {
        let stored = reqwest::Client::new()
            .put(format!(
                "{base}/api/v1/repos/{owner}/{owner}/actions/secrets/{name}",
                owner = seeded.owner
            ))
            .bearer_auth(&seeded.owner_token)
            .json(&serde_json::json!({ "value": value }))
            .send()
            .await
            .unwrap();
        assert_eq!(stored.status(), StatusCode::CREATED);
    }
    let quiet = job(&db, seeded.stage_id, "quiet", &["Build"]).await;
    rg_db::ops::pipeline_step_ops::set_job_context(&db, quiet, r#"{"secrets":[]}"#)
        .await
        .unwrap();

    // Names none: an old runner takes it, and it carries neither secret.
    let response = poll(&base, &seeded, Some("3")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(quiet));
    let variables = body["variables"].as_object().unwrap();
    assert!(
        !variables.contains_key("ALPHA") && !variables.contains_key("BRAVO"),
        "{body}"
    );
    assert_eq!(body["secrets"], serde_json::json!([]));

    let deploy = job(&db, seeded.stage_id, "deploy", &["Deploy"]).await;
    rg_db::ops::pipeline_step_ops::set_job_context(&db, deploy, r#"{"secrets":["ALPHA"]}"#)
        .await
        .unwrap();
    let response = poll(&base, &seeded, Some("3")).await;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    let error = response.json::<serde_json::Value>().await.unwrap()["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        error.contains(&format!("job #{deploy}")) && error.contains("secrets"),
        "{error}"
    );

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::SCOPED_SECRETS_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(deploy));
    let variables = body["variables"].as_object().unwrap();
    assert_eq!(variables["ALPHA"], "alpha-value", "{body}");
    assert!(!variables.contains_key("BRAVO"), "{body}");
    assert_eq!(body["secrets"], serde_json::json!(["ALPHA"]));
}

/// card_201c1acaec2e: `PLOMBIR_GIT_DOLLAR` is a `$` the server writes for the
/// runner. A secret stored under that name before it was reserved neither
/// takes its place in what an external runner is handed nor is announced as a
/// secret of the job, which would hide the `$` from the steps.
#[tokio::test]
async fn a_stored_secret_never_replaces_the_dollar_a_runner_is_handed() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "dollar").await;
    let stored = reqwest::Client::new()
        .put(format!(
            "{base}/api/v1/repos/{owner}/{owner}/actions/secrets/STORED_BEFORE",
            owner = seeded.owner
        ))
        .bearer_auth(&seeded.owner_token)
        .json(&serde_json::json!({ "value": "stored-before" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), StatusCode::CREATED);
    let renamed = db
        .execute_unprepared(
            "UPDATE ci_secrets SET name = 'PLOMBIR_GIT_DOLLAR' WHERE name = 'STORED_BEFORE'",
        )
        .await
        .unwrap();
    assert_eq!(renamed.rows_affected(), 1);
    let job_id = job(&db, seeded.stage_id, "build", &["Build"]).await;
    rg_db::ops::pipeline_step_ops::set_job_context(
        &db,
        job_id,
        r#"{"secrets":["PLOMBIR_GIT_DOLLAR"]}"#,
    )
    .await
    .unwrap();

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::SCOPED_SECRETS_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(job_id));
    assert_eq!(body["variables"]["PLOMBIR_GIT_DOLLAR"], "$", "{body}");
    assert_eq!(body["secrets"], serde_json::json!([]), "{body}");
}

/// card_201c1acaec2e: what a step or a needed job left is put into `env:` and
/// `working-directory` by the runner, and one of protocol 7 reads a `${NAME}`
/// in it as a variable of the job. It is refused such a job before it is given
/// one, and the job's own log tells its owner which runner to upgrade. Every
/// other job of steps goes to it as before.
#[tokio::test]
async fn an_output_put_into_a_field_needs_a_runner_that_keeps_it_text() {
    let (base, db) = spawn_test_app_with_db().await;
    let step = |fields: serde_json::Value| {
        let mut step = serde_json::json!({ "name": "Read", "run": "true" });
        step.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        step
    };
    let needed = "${{ needs.a.outputs.title }}";
    let left = "${{ steps.t.outputs.title }}";
    for (case, fields, variables, kept) in [
        (
            "env",
            step(serde_json::json!({ "env": { "TITLE": format!("t-{left}") } })),
            None,
            true,
        ),
        (
            "directory",
            step(serde_json::json!({ "working_directory": needed })),
            None,
            true,
        ),
        (
            "job-env",
            step(serde_json::json!({})),
            Some(serde_json::json!({ "TITLE": needed })),
            true,
        ),
        // The runner puts these into no such field, or they are no text
        // somebody chose.
        (
            "script",
            step(serde_json::json!({ "run": format!("echo '{left}'") })),
            None,
            false,
        ),
        (
            "result",
            step(serde_json::json!({ "env": { "T": "${{ steps.t.outcome }}" } })),
            None,
            false,
        ),
        (
            "plain",
            step(serde_json::json!({ "env": { "T": "${INPUT_TARGET}" } })),
            Some(serde_json::json!({ "INPUT_TARGET": "x" })),
            false,
        ),
    ] {
        let seeded = seed(&base, &db, &format!("text-{case}")).await;
        let created = rg_db::ops::pipeline_ops::create_job(
            &db,
            seeded.stage_id,
            case,
            "echo flat",
            None,
            None,
            variables.map(|variables| variables.to_string()).as_deref(),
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
        rg_db::ops::pipeline_step_ops::create_job_steps(
            &db,
            created.id,
            &serde_json::json!([fields]).to_string(),
            &["Read".to_string()],
        )
        .await
        .unwrap();
        rg_db::ops::pipeline_step_ops::set_job_context(&db, created.id, r#"{"secrets":[]}"#)
            .await
            .unwrap();

        let response = poll(&base, &seeded, Some("7")).await;
        if !kept {
            assert_eq!(response.status(), StatusCode::OK, "{case}");
            continue;
        }
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED, "{case}");
        let error = response.json::<serde_json::Value>().await.unwrap()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            error.contains(&format!("job #{}", created.id))
                && error.contains("Upgrade plombir-git-runner"),
            "{case}: {error}"
        );
        let waiting = rg_db::ops::pipeline_ops::get_job(&db, created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (waiting.status.as_str(), waiting.runner_id),
            ("pending", None),
            "{case}"
        );
        // Said once, however often the runner asks.
        let again = poll(&base, &seeded, Some("7")).await;
        assert_eq!(again.status(), StatusCode::UPGRADE_REQUIRED, "{case}");
        let log = rg_db::ops::pipeline_ops::get_job_log_slice(&db, created.id, 0, 10_000)
            .await
            .unwrap()
            .unwrap()
            .content
            .unwrap_or_default();
        let runner = format!("`runner-text-{case}`");
        assert_eq!(log.matches(&runner).count(), 1, "{case}: {log}");
        assert!(log.contains("Upgrade plombir-git-runner"), "{case}: {log}");

        let response = poll(&base, &seeded, Some("8")).await;
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let body = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(body["job_id"].as_i64(), Some(created.id), "{case}");
    }
}

/// W10E-R2: which job goes to a runner of which protocol, and what the job's log
/// says of a run that was not the workflow's. A workflow that ran on such a
/// runner before the server was upgraded runs on it still, and as it did; where
/// that is not what GitHub does, the log names it. A job it cannot run without
/// giving a secret away waits, and says so.
#[tokio::test]
async fn an_older_runner_is_handed_what_it_ran_before_and_the_log_names_the_difference() {
    let (base, db) = spawn_test_app_with_db().await;
    let plain = serde_json::json!({ "name": "Build", "run": "true" });
    let step = |fields: serde_json::Value| {
        let mut step = plain.clone();
        step.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::json!([plain, step])
    };
    let action = |fields: serde_json::Value| {
        let mut action = serde_json::json!({
            "after": 1,
            "uses": "actions/cache@v4",
            "condition": "success()",
            "does": { "cache": { "key": "k-${{ env.WEEK }}", "paths": ["kept"] } },
        });
        action
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::json!({ "secrets": [], "actions": [action] })
    };
    let decided = action(serde_json::json!({
        "id": "modules",
        "condition": "",
        "does": { "decided": { "taken": true, "cache": true } },
        "answered_before": true,
    }));
    let nothing = serde_json::json!({ "secrets": [] });
    // The `if:` of a step, which its runner answers.
    let asks = |case: &'static str, condition: &str, said: &'static str| {
        let steps = step(serde_json::json!({ "condition": condition }));
        (case, steps, serde_json::json!({ "secrets": [] }), 2, said)
    };
    let functions = "contains(), startsWith() and endsWith() tell upper case from lower case";
    let booleans = "true and false are compared with a text by their spelling";
    let letters = "== and != tell a letter beyond a-z from its capital";
    let cases = [
        ("plain", step(serde_json::json!({})), nothing.clone(), 2, ""),
        (
            "output-in-env",
            step(serde_json::json!({ "env": { "T": "${{ steps.t.outputs.title }}" } })),
            nothing,
            8,
            "",
        ),
        (
            "waits-for-a-step",
            step(serde_json::json!({})),
            action(serde_json::json!({ "condition": "steps.s.outputs.take == 'yes'" })),
            2,
            "not run: actions/cache@v4 (if: steps.s.outputs.take == 'yes')",
        ),
        (
            "written-variable",
            step(serde_json::json!({})),
            action(serde_json::json!({ "answered_before": true })),
            2,
            "actions/cache@v4 read the variables of the workflow's own env:",
        ),
        (
            "cache-hit",
            step(serde_json::json!({
                "condition": "steps.modules.outputs.cache-hit != 'true'"
            })),
            decided.clone(),
            2,
            "steps.modules.* was empty",
        ),
        (
            "cache-hit-in-a-script",
            step(serde_json::json!({ "run": "echo ${{ steps.modules.outcome }}" })),
            decided.clone(),
            2,
            "steps.modules.* was empty",
        ),
        (
            "cache-nobody-reads",
            step(serde_json::json!({})),
            decided,
            2,
            "",
        ),
        (
            "output-of-a-variable",
            step(serde_json::json!({})),
            serde_json::json!({
                "secrets": [],
                "outputs": { "branch": "${BRANCH}" },
                "env_outputs": { "branch": "${{ env.BRANCH }}" },
            }),
            2,
            "outputs: branch read the variables of the workflow's own env:",
        ),
        (
            "output-of-a-failed-job",
            step(serde_json::json!({})),
            serde_json::json!({
                "secrets": [],
                "outputs": { "version": "${{ steps.v.outputs.version }}" },
            }),
            2,
            "if the job failed, its outputs: are empty",
        ),
        asks(
            "prefix",
            "startsWith(github.ref_name, 'Release-')",
            functions,
        ),
        asks("not-a-prefix", "!startsWith(env.TARGET, 'prod')", functions),
        asks("suffix", "always() && endsWith(env.A, env.B)", functions),
        asks("no-letters", "contains(github.ref_name, '.')", ""),
        asks("function-and-text", "success() == 'true'", booleans),
        asks("negation-and-text", "!env.SKIP == 'true'", booleans),
        asks("group-and-boolean", "(env.DEPLOY) == true", booleans),
        asks("text-and-group", "'true' == (env.A == 'x')", booleans),
        asks("name-and-group", "env.FLAG != (always())", booleans),
        asks("either-and-text", "(env.A && always()) == 'true'", booleans),
        asks("two-booleans", "(env.A == 'x') == true", ""),
        asks("text-and-text", "env.DEPLOY == 'true'", ""),
        asks("text-and-itself", "env.DEPLOY == 'x == true'", ""),
        asks("letters", "env.CITY == 'ÉVRY'", letters),
        asks("two-names", "env.A != env.B", letters),
    ];
    let mut wrong = Vec::new();
    for (number, (case, steps, context, takes, said)) in cases.into_iter().enumerate() {
        for protocol in [7, 8, 9, 10] {
            let at = format!("{case} on {protocol}");
            let seeded = seed(&base, &db, &format!("since-{protocol}-{number}")).await;
            let job_id = job(&db, seeded.stage_id, case, &[]).await;
            rg_db::ops::pipeline_step_ops::create_job_steps(
                &db,
                job_id,
                &steps.to_string(),
                &["Build".to_string(), "Build".to_string()],
            )
            .await
            .unwrap();
            rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
                .await
                .unwrap();
            let read_log = || async {
                rg_db::ops::pipeline_ops::get_job_log_slice(&db, job_id, 0, 10_000)
                    .await
                    .unwrap()
                    .and_then(|slice| slice.content)
                    .unwrap_or_default()
            };
            let handed = poll(&base, &seeded, Some(&protocol.to_string()))
                .await
                .status();
            if protocol < takes {
                if handed != StatusCode::UPGRADE_REQUIRED {
                    wrong.push(format!("{at}: {handed}"));
                }
                let log = read_log().await;
                if !log.contains(&format!("takes runner protocol {takes}")) {
                    wrong.push(format!("{at}: does not say why it waits: {log}"));
                }
                continue;
            }
            if handed != StatusCode::OK {
                wrong.push(format!("{at}: {handed}"));
                continue;
            }
            let mut upload = reqwest::Client::new()
                .post(format!(
                    "{base}/api/v1/runners/{}/jobs/{job_id}/log",
                    seeded.runner_id
                ))
                .bearer_auth(&seeded.runner_token)
                .header("x-job-log-mode", "replace");
            // An older runner sends no protocol with a log.
            if protocol == 10 {
                upload = upload.header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10");
            }
            let sent = upload.body("built").send().await.unwrap();
            assert_eq!(sent.status(), StatusCode::OK, "{at}");
            let log = read_log().await;
            let differs = protocol < 10 && !said.is_empty();
            if differs && !(log.contains(said) && log.contains("Update plombir-git-runner")) {
                wrong.push(format!("{at}: no `{said}` in {log:?}"));
            }
            if !differs && log.trim_end() != "built" {
                wrong.push(format!("{at}: says {log:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An older runner gives up on a log the server does not take, and ends the job
/// all the same. What it did otherwise is in the log then too, and once.
#[tokio::test]
async fn the_difference_is_named_when_an_older_runner_lost_its_log() {
    let (base, db) = spawn_test_app_with_db().await;
    let said = "steps.modules.* was empty";
    let mut wrong = Vec::new();
    for (case, protocol, sends_a_log, times) in [
        ("lost", "8", false, 1),
        ("sent", "8", true, 1),
        ("now", "10", false, 0),
    ] {
        let seeded = seed(&base, &db, &format!("lost-log-{case}")).await;
        let job_id = job(&db, seeded.stage_id, case, &[]).await;
        let steps = serde_json::json!([
            { "name": "Build", "run": "echo ${{ steps.modules.outcome }}" }
        ]);
        let context = serde_json::json!({
            "secrets": [],
            "actions": [{
                "after": 0,
                "id": "modules",
                "uses": "actions/cache@v4",
                "condition": "",
                "does": { "decided": { "taken": true, "cache": true } },
                "answered_before": true,
            }],
        });
        rg_db::ops::pipeline_step_ops::create_job_steps(
            &db,
            job_id,
            &steps.to_string(),
            &["Build".to_string()],
        )
        .await
        .unwrap();
        rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
            .await
            .unwrap();
        let handed = poll(&base, &seeded, Some(protocol)).await;
        assert_eq!(handed.status(), StatusCode::OK, "{case}");
        let report = |what: &str| {
            let report = reqwest::Client::new()
                .post(format!(
                    "{base}/api/v1/runners/{}/jobs/{job_id}/{what}",
                    seeded.runner_id
                ))
                .bearer_auth(&seeded.runner_token);
            match protocol {
                "10" => report.header(rg_core::ci::RUNNER_PROTOCOL_HEADER, protocol),
                _ => report,
            }
        };
        let live = report("log").header("x-job-log-seq", "0").body("built\n");
        assert_eq!(live.send().await.unwrap().status(), StatusCode::OK);
        if sends_a_log {
            let whole = report("log").header("x-job-log-mode", "replace");
            let sent = whole.body("built\n").send().await.unwrap();
            assert_eq!(sent.status(), StatusCode::OK);
        }
        let end = serde_json::json!({ "status": "success", "exit_code": 0 });
        let finished = report("finish").json(&end).send().await.unwrap();
        assert_eq!(finished.status(), StatusCode::OK, "{case}");
        let log = rg_db::ops::pipeline_ops::get_job_log_slice(&db, job_id, 0, 10_000)
            .await
            .unwrap()
            .and_then(|slice| slice.content)
            .unwrap_or_default();
        if !log.starts_with("built") || log.matches(said).count() != times {
            wrong.push(format!("{case}: not {times} times in {log:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_201c1acaec2e: a job an older runner cannot run keeps it from no other.
/// The runner is handed the jobs behind it, oldest first, and is told to
/// upgrade only when none of them is left. The job it was passed over for
/// stays for a newer runner, and says in its log which one to upgrade.
#[tokio::test]
async fn an_old_runner_is_handed_the_next_job_it_can_run() {
    let (base, db) = spawn_test_app_with_db().await;
    let output = serde_json::json!({ "T": "${{ steps.t.outputs.title }}" });
    let service = serde_json::json!([{ "key": "db", "image": "postgres:17" }]);
    let archive = |using: &str| {
        serde_json::json!({
            "files": { "kind": "archive", "key": "a".repeat(64) },
            "using": using,
        })
    };
    for (case, protocol, fields, context) in [
        (
            "outputs",
            "7",
            serde_json::json!({ "env": output }),
            serde_json::json!({ "secrets": [] }),
        ),
        (
            "services",
            "2",
            serde_json::json!({}),
            serde_json::json!({ "services": service }),
        ),
        (
            "secrets",
            "3",
            serde_json::json!({}),
            serde_json::json!({ "secrets": ["ALPHA"] }),
        ),
        (
            "javascript",
            "4",
            serde_json::json!({ "action": archive("node20") }),
            serde_json::json!({}),
        ),
        (
            "composite",
            "5",
            serde_json::json!({ "action": archive(rg_core::ci::COMPOSITE_ACTION_USING) }),
            serde_json::json!({}),
        ),
    ] {
        let seeded = seed(&base, &db, &format!("next-{case}")).await;
        let mut waiting = Vec::new();
        for name in ["first", "second"] {
            let id = job(&db, seeded.stage_id, name, &[]).await;
            let mut step = serde_json::json!({ "name": "Read", "run": "true" });
            step.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            rg_db::ops::pipeline_step_ops::create_job_steps(
                &db,
                id,
                &serde_json::json!([step]).to_string(),
                &["Read".to_string()],
            )
            .await
            .unwrap();
            rg_db::ops::pipeline_step_ops::set_job_context(&db, id, &context.to_string())
                .await
                .unwrap();
            waiting.push(id);
        }
        let older = job(&db, seeded.stage_id, "older", &["Build"]).await;
        let newer = job(&db, seeded.stage_id, "newer", &["Build"]).await;

        for expected in [older, newer] {
            let response = poll(&base, &seeded, Some(protocol)).await;
            assert_eq!(response.status(), StatusCode::OK, "{case}");
            let body = response.json::<serde_json::Value>().await.unwrap();
            assert_eq!(body["job_id"].as_i64(), Some(expected), "{case}");
        }
        let response = poll(&base, &seeded, Some(protocol)).await;
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED, "{case}");
        let body = response.json::<serde_json::Value>().await.unwrap();
        let error = body["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(&format!("job #{}", waiting[0])),
            "{case}: {error}"
        );

        for id in waiting {
            let stored = rg_db::ops::pipeline_ops::get_job(&db, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (stored.status.as_str(), stored.runner_id),
                ("pending", None),
                "{case}"
            );
            if case == "outputs" {
                let log = rg_db::ops::pipeline_ops::get_job_log_slice(&db, id, 0, 10_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .content
                    .unwrap_or_default();
                assert_eq!(log.matches("`runner-next-outputs`").count(), 1, "{log}");
            }
        }
    }
}

/// card_a1290adf28fd: a job that runs a JavaScript action goes only to a
/// runner that runs them — protocol 4 is refused it by name — and that runner
/// fetches the action's files by the key its step names, and by no other.
#[tokio::test]
async fn a_javascript_action_goes_only_to_a_runner_that_runs_it_with_its_files() {
    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "javascript").await;
    let job_id = job(&db, seeded.stage_id, "build", &[]).await;
    let key = "c".repeat(64);
    let other = "d".repeat(64);
    let steps = serde_json::json!([{
        "name": "Set up Node",
        "run": "",
        "action": {
            "files": { "kind": "archive", "key": key },
            "repository": "actions/setup-node",
            "git_ref": "v4",
            "using": "node20",
            "entry": "dist/setup/index.js",
            "state": "node",
        },
    }]);
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job_id,
        &steps.to_string(),
        &["Set up Node".to_string()],
    )
    .await
    .unwrap();
    let archives = repo_root.join(rg_core::ci::ACTION_ARCHIVES_DIR);
    std::fs::create_dir_all(&archives).unwrap();
    std::fs::write(archives.join(format!("{key}.tar")), b"archive-bytes").unwrap();
    std::fs::write(archives.join(format!("{other}.tar")), b"someone-else").unwrap();

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::SCOPED_SECRETS_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    let error = response.json::<serde_json::Value>().await.unwrap()["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        error.contains(&format!("job #{job_id}")) && error.contains("JavaScript action"),
        "{error}"
    );

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::JS_ACTIONS_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(job_id));
    assert_eq!(body["steps"][0]["action"]["files"]["key"], key.as_str());

    let fetch = |key: String| {
        let base = base.clone();
        let token = seeded.runner_token.clone();
        let runner_id = seeded.runner_id;
        async move {
            reqwest::Client::new()
                .get(format!(
                    "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/actions/{key}"
                ))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
        }
    };
    let fetched = fetch(key.clone()).await;
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), b"archive-bytes");
    assert_eq!(fetch(other).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        fetch("../../etc".into()).await.status(),
        StatusCode::NOT_FOUND
    );
}

/// card_3e5298bfab47: a composite action's step that has the action's files
/// beside it goes only to a runner that fetches them — a JavaScript-actions
/// runner would start Node on it — and that runner may fetch the archive the
/// step names.
#[tokio::test]
async fn a_composite_action_with_its_files_goes_only_to_a_runner_that_fetches_them() {
    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "composite").await;
    let job_id = job(&db, seeded.stage_id, "build", &[]).await;
    let key = "e".repeat(64);
    let steps = serde_json::json!([{
        "name": "Scripts / Run sh ${GITHUB_ACTION_PATH}/hello.sh",
        "run": "sh ${GITHUB_ACTION_PATH}/hello.sh",
        "shell": "sh",
        "action": {
            "files": { "kind": "archive", "key": key },
            "repository": "tools/scripts",
            "git_ref": "v1",
            "using": rg_core::ci::COMPOSITE_ACTION_USING,
            "entry": "",
            "state": "__action1",
        },
    }]);
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        job_id,
        &steps.to_string(),
        &["Scripts / Run sh ${GITHUB_ACTION_PATH}/hello.sh".to_string()],
    )
    .await
    .unwrap();
    let archives = repo_root.join(rg_core::ci::ACTION_ARCHIVES_DIR);
    std::fs::create_dir_all(&archives).unwrap();
    std::fs::write(archives.join(format!("{key}.tar")), b"composite-bytes").unwrap();

    for older in [
        rg_core::ci::SCOPED_SECRETS_PROTOCOL,
        rg_core::ci::JS_ACTIONS_PROTOCOL,
    ] {
        let response = poll(&base, &seeded, Some(&older.to_string())).await;
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED, "{older}");
        let error = response.json::<serde_json::Value>().await.unwrap()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            error.contains(&format!("job #{job_id}"))
                && error.contains("composite action")
                && !error.contains("JavaScript"),
            "{older}: {error}"
        );
    }

    let response = poll(
        &base,
        &seeded,
        Some(&rg_core::ci::COMPOSITE_FILES_PROTOCOL.to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(job_id));
    let fetched = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/actions/{key}",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), b"composite-bytes");
}

/// card_1535b3af81ac: the job page reads an Actions job's `jobs.<id>.name`
/// beside the job's own name, which stays its id in the pipeline; a job the
/// workflow gave no name carries none.
#[tokio::test]
async fn the_job_page_shows_a_jobs_name_beside_its_id() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "named").await;
    let named = job(&db, seeded.stage_id, "build/b [os=linux]", &[]).await;
    job(&db, seeded.stage_id, "build/plain", &[]).await;
    rg_db::ops::pipeline_ops::set_job_display_name(&db, named, "Build on linux")
        .await
        .unwrap();

    let detail = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/repos/{owner}/{owner}/pipelines/{}",
            seeded.pipeline_id,
            owner = seeded.owner
        ))
        .bearer_auth(&seeded.owner_token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let jobs = detail["stages"][0]["jobs"]
        .as_array()
        .expect("the stage lists its jobs")
        .iter()
        .map(|job| {
            (
                job["name"].as_str().unwrap().to_string(),
                job["display_name"].as_str().map(str::to_string),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        jobs,
        [
            (
                "build/b [os=linux]".to_string(),
                Some("Build on linux".to_string())
            ),
            ("build/plain".to_string(), None),
        ],
        "{detail}"
    );
}

/// card_9f345eccf1e3: a run's `run-name:` reaches the API on the pipeline
/// itself — in the list and in the detail — so the pipeline list can show it;
/// a pipeline whose workflows named nothing answers `null`.
#[tokio::test]
async fn the_pipeline_api_shows_a_runs_name() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "run-named").await;
    let client = reqwest::Client::new();
    let get = |path: String| {
        let client = client.clone();
        let token = seeded.owner_token.clone();
        async move {
            client
                .get(path)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let repo = format!("{base}/api/v1/repos/{owner}/{owner}", owner = seeded.owner);
    let detail_url = format!("{repo}/pipelines/{}", seeded.pipeline_id);

    let unnamed = get(detail_url.clone()).await;
    assert!(unnamed["pipeline"]["run_name"].is_null(), "{unnamed}");

    db.execute_unprepared(&format!(
        "UPDATE pipelines SET run_name = 'Deploy staging' WHERE id = {}",
        seeded.pipeline_id
    ))
    .await
    .unwrap();
    let detail = get(detail_url).await;
    assert_eq!(detail["pipeline"]["run_name"], "Deploy staging", "{detail}");
    let list = get(format!("{repo}/pipelines")).await;
    let listed = list["data"]
        .as_array()
        .expect("the pipeline list")
        .iter()
        .find(|pipeline| pipeline["id"] == seeded.pipeline_id)
        .unwrap_or_else(|| panic!("the pipeline is listed: {list}"));
    assert_eq!(listed["run_name"], "Deploy staging", "{list}");
}

/// The two executors a workflow may meet: the server's own runner and the real
/// `plombir-git-runner` over HTTP.
const RUNNERS: [&str; 2] = ["embedded", "external"];

/// A pipeline one of [`RUNNERS`] ran to its end, from a file somebody pushed.
struct Ran {
    db: rg_db::DatabaseConnection,
    pipeline: rg_db::entities::pipeline::Model,
    jobs: std::collections::BTreeMap<String, rg_db::entities::pipeline_job::Model>,
    _dir: tempfile::TempDir,
}

impl Ran {
    fn log(&self, job: &str) -> String {
        let Some(job) = self.jobs.get(job) else {
            // A workflow that is refused has one job, whose log says why.
            let logs = self.jobs.iter().map(|(name, job)| (name, &job.log));
            panic!("no job {job}: {:?}", logs.collect::<Vec<_>>());
        };
        job.log.clone().unwrap_or_default()
    }

    /// The name of every artifact the pipeline published.
    async fn artifacts(&self) -> std::collections::BTreeSet<String> {
        rg_db::ops::artifact_ops::list_by_pipeline(&self.db, self.pipeline.id)
            .await
            .unwrap()
            .into_iter()
            .map(|artifact| artifact.name)
            .collect()
    }

    /// Whether `main` has a cache under `key`.
    async fn cached(&self, key: &str) -> bool {
        let hash =
            rg_core::ci_cache::CacheScope::for_pipeline("refs/heads/main", "main").save_hash(key);
        rg_db::ops::ci_retention_ops::find_cache_entry(&self.db, self.pipeline.repo_id, &hash)
            .await
            .unwrap()
            .is_some()
    }
}

/// What starts the pipeline of a [`Ran`].
#[derive(Clone, Copy, PartialEq)]
enum Started<'a> {
    Push,
    /// By hand, with these inputs.
    Dispatch(&'a [(&'a str, &'a str)]),
    /// A pull request from `feature/One` into `main`.
    PullRequest,
}

/// Push `workflow` as `ci.yml` to a new repository and wait for the pipeline.
async fn run_on(runner: &str, workflow: &str) -> Ran {
    run_started_by(runner, workflow, Started::Push).await
}

/// [`run_on`] for any event. The repository has the variable `REGION`.
async fn run_started_by(runner: &str, workflow: &str, started: Started<'_>) -> Ran {
    use sea_orm::ConnectionTrait;

    let external = runner == "external";
    let (db, dir) = crate::common::setup_test_db().await;
    // A runner lays its workspaces out by job id, and every test database
    // starts at 1: these ids are no sibling's.
    db.execute_unprepared(&format!(
        "INSERT INTO sqlite_sequence (name, seq) VALUES ('pipeline_jobs', {})",
        60_000_000 + i64::from(std::process::id()) * 100
    ))
    .await
    .unwrap();
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = crate::common::build_test_app_state_with(
        db.clone(),
        repo_root,
        StateOverrides {
            ci_engine: Some(std::sync::Arc::new(rg_ci::CiEngine::new())),
            ..StateOverrides::default()
        },
    );
    state.external_runners = external;
    state.allow_host_runner = !external;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (token, user_id) = register_full(&base, "ran", "ran@example.com").await;
    let send = |path: &str, body: serde_json::Value| {
        reqwest::Client::new()
            .post(format!("{base}/api/v1/repos{path}"))
            .bearer_auth(&token)
            .json(&body)
            .send()
    };
    let created = send("", serde_json::json!({ "name": "ci" })).await.unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    rg_db::ops::ci_variable_ops::upsert(
        &db,
        rg_db::ops::ci_variable_ops::Owner::Repository(repo_id),
        "REGION",
        "eu-west",
        user_id,
    )
    .await
    .unwrap();
    let mut requests = vec![(
        "/ran/ci/contents/.gitea/workflows/ci.yml",
        serde_json::json!({ "branch": "main", "content": workflow, "message": "ci" }),
    )];
    match started {
        Started::Push => {}
        Started::Dispatch(inputs) => requests.push((
            "/ran/ci/pipelines",
            serde_json::json!({
                "ref": "main",
                "inputs": inputs.iter().copied().collect::<std::collections::BTreeMap<_, _>>(),
            }),
        )),
        Started::PullRequest => requests.extend([
            (
                "/ran/ci/branches",
                serde_json::json!({ "name": "feature/One", "from": "main" }),
            ),
            (
                "/ran/ci/contents/one.txt",
                serde_json::json!({ "branch": "feature/One", "content": "1", "message": "one" }),
            ),
            (
                "/ran/ci/pulls",
                serde_json::json!({ "title": "One", "head": "feature/One", "base": "main" }),
            ),
        ]),
    }
    for (path, body) in requests {
        let answered = send(path, body).await.unwrap();
        let status = answered.status();
        let text = answered.text().await.unwrap();
        assert!(status.is_success(), "{runner}: {path}: {status} {text}");
    }

    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = if external {
        let (registered, runner_token) = rg_db::ops::runner_ops::register_runner(
            &db,
            repo_id,
            "ran",
            r#"["ubuntu-latest"]"#,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        Some(tokio::spawn(
            rg_runner::run_jobs_until_shutdown_checking_every(
                reqwest::Client::new(),
                base.clone(),
                registered.id,
                runner_token,
                rg_runner::JobLimits::default(),
                async {
                    drop(stopped.await);
                },
                std::time::Duration::from_millis(500),
            ),
        ))
    } else {
        None
    };

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    let (pipeline, jobs) = loop {
        let (pipelines, _) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 1)
                .await
                .unwrap();
        let mut state = "no pipeline".to_owned();
        if let Some(pipeline) = pipelines.into_iter().next() {
            let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipeline.id)
                .await
                .unwrap();
            if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&pipeline.status) {
                break (pipeline, jobs);
            }
            state = format!(
                "{}: {:?}",
                pipeline.status,
                jobs.iter()
                    .map(|job| (&job.name, &job.status))
                    .collect::<Vec<_>>()
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{runner}: the pipeline never ended: {state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    drop(stop);
    if let Some(agent) = agent {
        tokio::time::timeout(std::time::Duration::from_secs(20), agent)
            .await
            .unwrap()
            .unwrap();
    }
    Ran {
        db,
        pipeline,
        // A workflow's jobs are named after its file.
        jobs: jobs
            .into_iter()
            .map(|job| (job.name.trim_start_matches("ci/").to_owned(), job))
            .collect(),
        _dir: dir,
    }
}

/// card_b3550f66c6ae: the `if:` of `actions/cache` and `actions/upload-artifact`
/// reads what a needed job or an earlier step left. It was answered when the
/// workflow was read, before either had run, and the action was gone without a
/// word. The same value through an `env:` gives the same answer, and so do both
/// runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_built_in_action_is_decided_by_what_ran_before_it() {
    // The condition, whether it holds.
    let direct = [
        ("needs.produce.outputs.cache == 'yes'", true),
        ("needs.produce.outputs.cache == 'no'", false),
        ("needs.produce.result == 'success'", true),
        ("needs.produce.outputs.missing", false),
        ("steps.before.outputs.kept == 'yes'", true),
        ("steps.before.outputs.kept != 'yes'", false),
        ("steps.before.outcome == 'success'", true),
        ("steps.failed.outcome == 'failure'", true),
        ("steps.failed.conclusion == 'failure'", false),
        (
            "matrix.os == 'linux' && steps.before.outputs.kept == 'yes'",
            true,
        ),
        (
            "matrix.os == 'mac' && needs.produce.outputs.cache == 'yes'",
            false,
        ),
        (
            "github.ref_name == 'main' && needs.produce.outputs.cache == steps.before.outputs.kept",
            true,
        ),
    ];
    let through_env = [
        ("env.JOB_CACHE == 'yes'", true),
        ("env.JOB_CACHE == 'no'", false),
        ("env.STEP_CACHE == 'yes on linux'", true),
        ("env.STEP_CACHE == 'yes on mac'", false),
        ("env.STEP_KEPT == 'yes'", true),
        ("env.STEP_KEPT != 'yes'", false),
    ];
    for runner in RUNNERS {
        for cases in [&direct[..], &through_env[..]] {
            let mut workflow = String::from(
                r#"on: push
jobs:
  produce:
    runs-on: ubuntu-latest
    outputs:
      cache: ${{ steps.p.outputs.cache }}
    steps:
      - id: p
        run: echo cache=yes >> "$GITHUB_OUTPUT"
"#,
            );
            for (n, (condition, _)) in cases.iter().enumerate() {
                workflow.push_str(&format!(
                    r#"  job-{n}:
    runs-on: ubuntu-latest
    needs: produce
    strategy:
      matrix:
        os: [linux]
    env:
      JOB_CACHE: ${{{{ needs.produce.outputs.cache }}}}
    steps:
      - id: before
        run: |
          mkdir -p out && echo built > out/file
          echo kept=yes >> "$GITHUB_OUTPUT"
      - id: failed
        continue-on-error: true
        run: exit 1
      - uses: actions/cache@v4
        if: {condition}
        env: &step
          STEP_CACHE: ${{{{ needs.produce.outputs.cache }}}} on ${{{{ matrix.os }}}}
          STEP_KEPT: ${{{{ steps.before.outputs.kept }}}}
        with: {{ path: out, key: "job-{n}" }}
      - run: echo after
      - uses: actions/upload-artifact@v4
        if: {condition}
        env: *step
        with: {{ path: out, name: "job-{n}" }}
"#
                ));
            }
            let ran = run_on(runner, &workflow).await;
            assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
            let artifacts = ran.artifacts().await;
            for (n, (condition, holds)) in cases.iter().enumerate() {
                let name = format!("job-{n}");
                assert_eq!(
                    (ran.cached(&name).await, artifacts.contains(&name)),
                    (*holds, *holds),
                    "{runner}, `if: {condition}`: (cache, artifact); {}",
                    ran.log(&format!("{name} [os=linux]"))
                );
            }
        }
    }
}

/// Such a cache is restored where it stands, after the steps before it, and
/// what one of them wrote to `$GITHUB_ENV` decides it as well. One whose `if:`
/// is false says so in the job's log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cache_decided_by_a_step_is_restored_after_it() {
    const WORKFLOW: &str = r#"on: push
jobs:
  save:
    runs-on: ubuntu-latest
    steps:
      - id: s
        run: |
          mkdir -p kept && echo saved > kept/file
          echo take=yes >> "$GITHUB_OUTPUT"
      - uses: actions/cache@v4
        if: steps.s.outputs.take == 'yes'
        with: { path: kept, key: "shared" }
  restore:
    runs-on: ubuntu-latest
    needs: save
    env:
      DECLARED: before
    steps:
      - run: |
          test -e kept/file || echo "absent at first"
          echo WRITTEN=yes >> "$GITHUB_ENV"
          echo DECLARED=after >> "$GITHUB_ENV"
      - uses: actions/cache@v4
        if: env.WRITTEN == 'yes' && env.DECLARED == 'after'
        with: { path: kept, key: "shared" }
      - run: echo "then $(cat kept/file)"
      - uses: actions/cache@v4
        if: env.WRITTEN == 'no' || env.DECLARED == 'before'
        with: { path: kept, key: "unwanted" }
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        let log = ran.log("restore");
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
        for line in [
            "absent at first",
            "then saved",
            "actions/cache@v4 was skipped: its if: env.WRITTEN == 'no' || env.DECLARED == \
             'before' is false",
        ] {
            assert!(log.contains(line), "{runner}: no {line:?} in {log}");
        }
        assert!(!ran.cached("unwanted").await, "{runner}");
    }
}

/// W10E-N1, N2: a built-in action reads a variable as the steps before it left
/// it, in its `if:` and in every field of its `with:`. The steps write by way of
/// a script, which says nothing of `$GITHUB_ENV` in the workflow, and to
/// variables the workflow declares as well as to new ones. The cache is found
/// again under the key it was saved with, on either runner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_built_in_action_reads_what_a_step_wrote_on_both_runners() {
    // The key as the workflow writes it, and as it is.
    let keys = [
        ("new-${{ env.WEEK }}", "new-31"),
        ("declared-${{ env.STAMP }}", "declared-after"),
        ("as-a-shell-$WEEK", "as-a-shell-31"),
        ("small-${{ env.lower }}", "small-case"),
        ("nobody-${{ env.NOBODY }}-wrote", "nobody--wrote"),
        ("untouched-${{ env.SYSTEM }}", "untouched-linux on main"),
        ("own-${{ env.OWN }}", "own-31 after"),
        ("text-${{ env.LOOKS }}", "text-${STAMP}"),
        (
            "all-${{ matrix.os }}-${{ github.ref_name }}-${{ env.WEEK }}",
            "all-linux-main-31",
        ),
    ];
    let mut workflow = String::from("on: push\njobs:\n");
    for (n, (key, _)) in keys.iter().enumerate() {
        for (job, needs) in [("save", String::new()), ("use", format!("save-{n}"))] {
            workflow.push_str(&format!(
                r#"  {job}-{n}:
    runs-on: ubuntu-latest
    needs: [{needs}]
    strategy: {{ matrix: {{ os: [linux] }} }}
    env:
      STAMP: before
      PLACE: nowhere
      WANTED: "no"
      SYSTEM: ${{{{ matrix.os }}}} on ${{{{ github.ref_name }}}}
    steps:
      - run: |
          file=ENV; eval "file=\$GITHUB_$file"
          printf 'WEEK=31\nSTAMP=after\nPLACE=kept\nWANTED=yes\nlower=case\n' >> "$file"
          printf 'LOOKS=$%s\n' '{{STAMP}}' >> "$file"
      - id: cache
        if: env.WANTED == 'yes' && env.WANTED != 'always()'
        uses: actions/cache@v4
        env: {{ OWN: "${{{{ env.WEEK }}}} ${{{{ env.STAMP }}}}" }}
        with:
          path: ${{{{ env.PLACE }}}}
          key: {key}
      - run: |
          mkdir -p kept && echo built > kept/file
          echo "hit [${{{{ steps.cache.outputs.cache-hit }}}}]"
      - uses: actions/upload-artifact@v4
        with:
          name: {job}-{n}-${{{{ env.WEEK }}}}-${{{{ matrix.os }}}}
          path: ${{{{ env.PLACE }}}}/file
"#
            ));
        }
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let artifacts = ran.artifacts().await;
        for (n, (key, filled)) in keys.iter().enumerate() {
            if !ran.cached(filled).await {
                wrong.push(format!("{runner}: `{key}` is not kept as `{filled}`"));
            }
            for (job, hit) in [("save", "hit []"), ("use", "hit [true]")] {
                let log = ran.log(&format!("{job}-{n} [os=linux]"));
                if !log.lines().any(|line| line == hit) {
                    wrong.push(format!("{runner}, {job} `{key}`: no `{hit}` in\n{log}"));
                }
                let name = format!("{job}-{n}-31-linux");
                if !artifacts.contains(&name) {
                    wrong.push(format!(
                        "{runner}: no artifact {name}; {artifacts:?}\n{log}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A runner that does not know of such actions is still handed the job, and the
/// job's log says what it left out.
#[tokio::test]
async fn the_log_says_which_actions_an_old_runner_left_out() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "left-out").await;
    let context = serde_json::json!({
        "outputs": { "branch": "${BRANCH}", "version": "1" },
        "env_outputs": { "branch": "${{ env.BRANCH }}" },
        "actions": [{
            "after": 1,
            "uses": "actions/cache@v4",
            "condition": "steps.s.outputs.take == 'yes'",
            "does": { "cache": { "key": "k", "paths": ["kept"] } },
        }, {
            "after": 1,
            "uses": "actions/upload-artifact@v4",
            "condition": "success()",
            "does": { "artifact": { "name": "built-${{ env.WEEK }}", "paths": ["kept"] } },
            "answered_before": true,
        }],
        "settled_actions": { "cache": ["settled", ["out"]], "artifact": null },
    });
    // Both of one stage, so that the end of the first does not end the pipeline.
    let mut jobs = Vec::new();
    for name in ["first", "second"] {
        let job_id = job(&db, seeded.stage_id, name, &["Build"]).await;
        rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
            .await
            .unwrap();
        let row = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        let mut row = row.into_active_model();
        row.artifacts = Set(Some(r#"{"name":"built-1","paths":["kept"]}"#.to_owned()));
        row.update(&db).await.unwrap();
        jobs.push(job_id);
    }
    for (job_id, protocol, left_out) in [(jobs[0], "9", true), (jobs[1], "10", false)] {
        let handed = poll(&base, &seeded, Some(protocol)).await;
        assert_eq!(handed.status(), StatusCode::OK, "protocol {protocol}");
        let handed = handed.json::<serde_json::Value>().await.unwrap();
        assert_eq!(handed["actions"], context["actions"]);
        // Nor does it read a variable in the job's outputs.
        let of_env = if left_out { "outputs" } else { "env_outputs" };
        assert_eq!(handed["outputs"]["branch"], context[of_env]["branch"]);
        assert_eq!(handed["outputs"]["version"], "1");
        // What the variables said before a step wrote them is all it can go by.
        let (name, paths, key) = if left_out {
            (
                serde_json::json!("built-1"),
                serde_json::json!(["kept"]),
                Default::default(),
            )
        } else {
            (
                Default::default(),
                Default::default(),
                serde_json::json!("settled"),
            )
        };
        assert_eq!(handed["cache_key"], key, "protocol {protocol}");
        assert_eq!(handed["artifact_name"], name, "protocol {protocol}");
        assert_eq!(handed["artifact_paths"], paths, "protocol {protocol}");
        let mut upload = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/log",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header("x-job-log-mode", "replace");
        // An older runner sends no protocol with a log.
        if !left_out {
            upload = upload.header(rg_core::ci::RUNNER_PROTOCOL_HEADER, protocol);
        }
        let sent = upload.body("built").send().await.unwrap();
        assert_eq!(sent.status(), StatusCode::OK);
        let log = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap()
            .log
            .unwrap_or_default();
        assert!(log.starts_with("built"), "{log}");
        assert_eq!(
            log.contains("not run: actions/cache@v4 (if: steps.s.outputs.take == 'yes')"),
            left_out,
            "protocol {protocol}: {log}"
        );
        // This one it did take, and by the variables as they were.
        assert_eq!(
            log.contains("actions/upload-artifact@v4 read the variables of the workflow's own"),
            left_out,
            "protocol {protocol}: {log}"
        );
        assert!(!log.contains("not run: actions/upload-artifact"), "{log}");
        // The runner takes its next job.
        let finished = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/finish",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .json(&serde_json::json!({ "status": "success", "exit_code": 0 }))
            .send()
            .await
            .unwrap();
        assert_eq!(finished.status(), StatusCode::OK);
    }
}

/// How a line of the table tests begins in a log.
const PRINTED: &str = "printed";

/// Every expression docs/gitea-actions.md names, with its value, in every place
/// it may be written: a `run:` bare, between quotes and in a here-document, an
/// `env:`, and a step's `if:`, compared with that value.
fn a_step_for_each_value(values: &[(&str, &str)]) -> String {
    let mut steps = String::new();
    for (n, (expression, value)) in values.iter().enumerate() {
        let compared = |operator: &str| {
            let value = value.replace('\'', "''");
            serde_json::to_string(&format!("{expression} {operator} '{value}'")).unwrap()
        };
        let (equal, unequal) = (compared("=="), compared("!="));
        steps.push_str(&format!(
            r#"      - name: value {n}
        env:
          VALUE: ${{{{ {expression} }}}}
        run: |
          echo "{PRINTED} {n} double [${{{{ {expression} }}}}]"
          echo '{PRINTED} {n} single [${{{{ {expression} }}}}]'
          echo "{PRINTED} {n} env [$VALUE]"
          cat <<'TEXT'
          {PRINTED} {n} document [${{{{ {expression} }}}}]
          TEXT
      - name: value {n} equal
        if: {equal}
        run: "true"
      - name: value {n} unequal
        if: {unequal}
        run: "true"
"#
        ));
    }
    steps
}

/// A step for every condition, which runs when it holds.
fn a_step_for_each_condition(conditions: &[(&str, bool)]) -> String {
    let mut steps = String::new();
    for (n, (condition, _)) in conditions.iter().enumerate() {
        let condition = serde_json::to_string(condition).unwrap();
        steps.push_str(&format!(
            "      - name: condition {n}\n        if: {condition}\n        run: \"true\"\n"
        ));
    }
    steps
}

/// What of `values` and `conditions` came out otherwise in job `job` of `ran`.
async fn wrong_in(
    ran: &Ran,
    job: &str,
    values: &[(&str, &str)],
    conditions: &[(&str, bool)],
) -> Vec<String> {
    let log = ran.log(job);
    let steps = rg_db::ops::pipeline_step_ops::list_step_summaries(&ran.db, &[ran.jobs[job].id])
        .await
        .unwrap()
        .into_iter()
        .map(|step| (step.name, step.status))
        .collect::<std::collections::BTreeMap<_, _>>();
    let ran_step = |name: String| match steps.get(&name).map(String::as_str) {
        Some("success") => Ok(true),
        Some("skipped") => Ok(false),
        other => Err(format!("step `{name}` is {other:?}")),
    };
    let mut wrong = Vec::new();
    for (n, (expression, value)) in values.iter().enumerate() {
        for place in ["double", "single", "env", "document"] {
            let printed = format!("{PRINTED} {n} {place} [");
            let line = log.lines().find(|line| line.starts_with(&printed));
            if line != Some(&format!("{printed}{value}]")) {
                wrong.push(format!("${{{{ {expression} }}}}, {place}: {line:?}"));
            }
        }
        for (name, expected) in [("equal", true), ("unequal", false)] {
            let decided = ran_step(format!("value {n} {name}"));
            if decided != Ok(expected) {
                wrong.push(format!("`{expression}` {name} to '{value}': {decided:?}"));
            }
        }
    }
    for (n, (condition, holds)) in conditions.iter().enumerate() {
        let decided = ran_step(format!("condition {n}"));
        if decided != Ok(*holds) {
            wrong.push(format!("`if: {condition}`: {decided:?}, not {holds}"));
        }
    }
    wrong
}

/// Every value and condition a step may read, on either runner, in a pushed
/// commit, a run started by hand and a pull request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_reads_the_same_values_on_both_runners() {
    // What a step reads whatever started its pipeline.
    let everywhere = [
        ("github.repository", "ran/ci"),
        ("github.repository_owner", "ran"),
        ("github.event.schedule", ""),
        ("vars.REGION", "eu-west"),
        ("vars.region", "eu-west"),
        ("vars.MISSING", ""),
        ("env.WORKFLOW", "from the workflow"),
        ("env.JOB", "from the job"),
        ("env.BRANCH_OF_JOB", "linux of ran"),
        ("steps.out.outputs.word", "kept"),
        ("steps.out.outputs.missing", ""),
        ("steps.out.outcome", "success"),
        ("steps.out.conclusion", "success"),
        ("steps.flaky.outcome", "failure"),
        ("steps.flaky.conclusion", "success"),
        ("steps.left-out.outcome", "skipped"),
        ("steps.left-out.conclusion", "skipped"),
        ("needs.produce.outputs.word", "made"),
        ("needs.produce.result", "success"),
    ];
    let conditions = [
        ("vars.REGION", true),
        ("vars.MISSING", false),
        ("!vars.MISSING", true),
        ("env.UNSET", false),
        ("env.QUOTED == 'it''s'", true),
        ("env.QUOTED == 'its'", false),
        ("env.WRITTEN == 'by a step'", true),
        ("env.JOB == 'FROM THE JOB'", true),
        ("env.JOB != 'FROM THE JOB'", false),
        ("contains(env.JOB, 'THE')", true),
        ("contains(env.JOB, 'workflow')", false),
        ("startsWith(env.JOB, 'From')", true),
        ("startsWith(env.JOB, 'job')", false),
        ("endsWith(env.JOB, 'JOB')", true),
        ("endsWith(env.JOB, 'from')", false),
        ("${{ vars.REGION == 'eu-west' }}", true),
        ("${{ vars.REGION == 'us-east' }}", false),
        (
            "vars.REGION == 'x' && vars.REGION == 'y' || vars.REGION",
            true,
        ),
        (
            "vars.REGION == 'x' && (vars.REGION == 'y' || vars.REGION)",
            false,
        ),
        (
            "!(vars.REGION == 'x') && !contains(vars.REGION, 'us')",
            true,
        ),
        ("true", true),
        ("false", false),
        ("success()", true),
        ("failure()", false),
        ("always()", true),
        ("cancelled()", false),
        ("!cancelled()", true),
        ("failure() || steps.flaky.outcome == 'failure'", true),
        (
            "steps.out.outputs.word == needs.produce.outputs.word",
            false,
        ),
    ];
    type Values<'a> = &'a [(&'a str, &'a str)];
    type Conditions<'a> = &'a [(&'a str, bool)];
    let events: [(Started, Values, Conditions); 3] = [
        (
            Started::Push,
            &[
                ("github.event_name", "push"),
                ("github.ref", "refs/heads/main"),
                ("github.ref_name", "main"),
                ("github.head_ref", ""),
                ("github.base_ref", ""),
                // The workflow has inputs, and nobody was asked for them.
                ("inputs.note", ""),
                ("inputs.deploy", ""),
                ("github.event.inputs.deploy", ""),
            ],
            &[
                ("inputs.deploy", false),
                ("inputs.deploy == true", false),
                ("github.event.inputs.deploy", false),
                ("github.ref == 'REFS/HEADS/MAIN'", true),
            ],
        ),
        (
            Started::Dispatch(&[
                ("deploy", "false"),
                ("wet", "true"),
                ("count", "3"),
                ("note", "it's ${JOB} \"here\" \\"),
            ]),
            &[
                ("github.event_name", "workflow_dispatch"),
                ("github.ref_name", "main"),
                ("inputs.note", "it's ${JOB} \"here\" \\"),
                ("inputs.level", "info"),
                ("inputs.count", "3"),
                ("github.event.inputs.note", "it's ${JOB} \"here\" \\"),
                ("github.event.inputs.deploy", "false"),
                ("github.event.inputs.wet", "true"),
                ("github.event.inputs.level", "info"),
            ],
            &[
                ("inputs.deploy", false),
                ("!inputs.deploy", true),
                ("inputs.deploy == false", true),
                ("inputs.wet", true),
                ("inputs.wet == true", true),
                ("github.event.inputs.deploy", true),
                ("inputs.level == 'INFO'", true),
            ],
        ),
        (
            Started::PullRequest,
            &[
                ("github.event_name", "pull_request"),
                ("github.ref", "refs/pull/1/head"),
                ("github.ref_name", "refs/pull/1/head"),
                ("github.head_ref", "feature/One"),
                ("github.base_ref", "main"),
            ],
            &[
                ("startsWith(github.head_ref, 'feature/')", true),
                ("github.base_ref == 'main'", true),
                ("github.head_ref == github.base_ref", false),
            ],
        ),
    ];
    // After a step failed.
    let after_a_failure = [
        ("success()", false),
        ("failure()", true),
        ("always()", true),
        ("cancelled()", false),
        ("!cancelled()", true),
        ("vars.REGION", false),
        ("steps.bad.outcome == 'failure'", false),
        ("failure() && steps.bad.outcome == 'failure'", true),
        ("always() && steps.bad.conclusion == 'failure'", true),
        ("failure() && steps.bad.conclusion == 'success'", false),
        ("failure() && vars.REGION == 'us-east'", false),
        ("!failure()", false),
        ("success() || failure()", true),
    ];

    let mut wrong = Vec::new();
    for runner in RUNNERS {
        for (started, of_the_event, its_conditions) in &events {
            let (trigger, name) = match started {
                Started::PullRequest => ("  pull_request:\n", "pull request"),
                Started::Push => ("  push:\n", "push"),
                Started::Dispatch(_) => ("", "dispatch"),
            };
            let values = [&everywhere[..], *of_the_event].concat();
            let conditions = [&conditions[..], *its_conditions].concat();
            let workflow = format!(
                r#"on:
{trigger}  workflow_dispatch:
    inputs:
      deploy: {{ type: boolean }}
      wet: {{ type: boolean }}
      count: {{ type: number }}
      note: {{ type: string }}
      level: {{ type: choice, options: [debug, info], default: info }}
env:
  WORKFLOW: from the workflow
  JOB: from the workflow
jobs:
  produce:
    runs-on: ubuntu-latest
    outputs:
      word: ${{{{ steps.p.outputs.word }}}}
    steps:
      - id: p
        run: echo word=made >> "$GITHUB_OUTPUT"
  read:
    runs-on: ubuntu-latest
    needs: produce
    strategy:
      matrix:
        os: [linux]
    env:
      JOB: from the job
      QUOTED: "it's"
      BRANCH_OF_JOB: ${{{{ matrix.os }}}} of ${{{{ github.repository_owner }}}}
    steps:
      - id: out
        run: |
          echo word=kept >> "$GITHUB_OUTPUT"
          echo "WRITTEN=by a step" >> "$GITHUB_ENV"
      - id: flaky
        continue-on-error: true
        run: exit 1
      - id: left-out
        if: vars.MISSING
        run: "true"
{}{}  fails:
    runs-on: ubuntu-latest
    steps:
      - id: bad
        run: exit 1
{}"#,
                a_step_for_each_value(&values),
                a_step_for_each_condition(&conditions),
                a_step_for_each_condition(&after_a_failure),
            );
            let ran = run_started_by(runner, &workflow, *started).await;
            let mut found = wrong_in(&ran, "read [os=linux]", &values, &conditions).await;
            found.extend(wrong_in(&ran, "fails", &[], &after_a_failure).await);
            wrong.extend(
                found
                    .into_iter()
                    .map(|found| format!("{runner}, {name}: {found}")),
            );
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The files a step leaves for the next ones, and the fields besides `run:`,
/// `env:` and `if:` that read an expression.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_leaves_the_same_behind_on_both_runners() {
    const WORKFLOW: &str = r#"on: push
defaults:
  run:
    working-directory: one
jobs:
  lay-out:
    runs-on: ubuntu-latest
    env:
      BRANCH: ${{ github.ref_name }}
    outputs:
      branch: on ${{ env.BRANCH }}
      dir: ${{ steps.where.outputs.dir }}
      lines: ${{ steps.where.outputs.lines }}
      region: ${{ vars.REGION }} ${{ env.LATER }}
    steps:
      - id: where
        working-directory: .
        run: |
          mkdir -p one two bin
          printf '#!/bin/sh\necho tool ran\n' > bin/tool && chmod +x bin/tool
          echo "$PWD/bin" >> "$GITHUB_PATH"
          echo dir=two >> "$GITHUB_OUTPUT"
          printf 'lines<<END\nfirst\nsecond\nEND\n' >> "$GITHUB_OUTPUT"
          printf 'SEVERAL<<END\nthird\nfourth\nEND\n' >> "$GITHUB_ENV"
          echo LATER=later >> "$GITHUB_ENV"
          echo "in the summary" >> "$GITHUB_STEP_SUMMARY"
      - run: echo "default $(basename "$PWD")"
      - working-directory: ${{ steps.where.outputs.dir }}
        run: echo "from an output $(basename "$PWD")"
      - run: tool
      - run: echo "$SEVERAL" | tr '\n' '+'
      - env: { LATER: its own }
        run: echo "its env $LATER"
      - run: echo "and then $LATER"
      - env: { LINES: "${{ steps.where.outputs.lines }}" }
        run: echo "$LINES" | tr '\n' '-'
      - shell: python3 {0}
        run: print("python [${{ steps.where.outputs.dir }}]" + " [${{ vars.REGION }}]")
      - shell: sh
        run: echo "sh ${{ steps.where.outcome }}"
  read:
    runs-on: ubuntu-latest
    needs: lay-out
    env:
      LINES: ${{ needs.lay-out.outputs.lines }}
    defaults:
      run:
        working-directory: .
    steps:
      - run: echo "$LINES" | tr '\n' '/'
      - run: mkdir -p two && echo "region ${{ needs.lay-out.outputs.region }}"
      - run: echo '${{ needs.lay-out.outputs.branch }}'
      - working-directory: ${{ needs.lay-out.outputs.dir }}
        run: echo "from a needed job $(basename "$PWD")"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        let first = ran.log("lay-out");
        let second = ran.log("read");
        assert_eq!(
            ran.pipeline.status, "success",
            "{runner}: {first}\n{second}"
        );
        for said in [
            "in the summary",
            "default one",
            "from an output two",
            "tool ran",
            "third+fourth+",
            "its env its own",
            "and then later",
            "first-second-",
            "python [two] [eu-west]",
            "sh success",
        ] {
            assert!(
                first.lines().any(|line| line.trim_end() == said),
                "{runner}: no `{said}` in\n{first}"
            );
        }
        for said in [
            "first/second/",
            "region eu-west later",
            "on main",
            "from a needed job two",
        ] {
            assert!(
                second.lines().any(|line| line.trim_end() == said),
                "{runner}: no `{said}` in\n{second}"
            );
        }
    }
}

/// Whether a job runs, by its `if:` and by what became of the jobs it needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_decided_the_same_on_both_runners() {
    // The jobs it needs, its condition, whether it runs.
    let cases = [
        ("", "github.ref_name == 'main'", true),
        ("", "github.event_name == 'pull_request'", false),
        ("", "env.PLACE == 'linux in eu-west'", true),
        ("", "env.PLACE == 'mac in eu-west'", false),
        ("", "matrix.os == 'linux'", true),
        ("", "matrix.os == 'mac'", false),
        ("", "vars.REGION == 'EU-WEST'", true),
        ("", "always() && !failure() && !cancelled()", true),
        ("", "inputs.deploy", false),
        ("good", "", true),
        ("good", "needs.good.outputs.word == 'made'", true),
        ("good", "needs.good.outputs.word != 'made'", false),
        ("good", "needs.good.result == 'success'", true),
        ("good", "failure()", false),
        (
            "good",
            "matrix.os == 'linux' && needs.good.outputs.word",
            true,
        ),
        ("bad", "", false),
        ("bad", "success()", false),
        ("bad", "vars.REGION", false),
        ("bad", "failure()", true),
        ("bad", "always()", true),
        ("bad", "!cancelled()", true),
        ("bad", "failure() && needs.bad.result == 'failure'", true),
        ("bad", "always() && needs.bad.result == 'success'", false),
        (
            "bad",
            "always() && needs.bad.outputs.word == 'before'",
            true,
        ),
        (
            "good, bad",
            "always() && needs.good.result == 'success'",
            true,
        ),
        ("good, bad", "", false),
        // Reached only through the job that was skipped because of `bad`.
        ("after-bad", "", false),
        ("after-bad", "failure()", true),
        (
            "after-bad",
            "always() && needs.after-bad.result == 'skipped'",
            true,
        ),
        // Skipped by its own condition, with nothing failed.
        ("left-out", "", false),
        ("left-out", "failure()", false),
        ("left-out", "always()", true),
        ("let-through", "", true),
        ("let-through", "needs.let-through.result == 'success'", true),
        ("let-through", "failure()", false),
    ];
    let mut workflow = String::from(
        r#"on:
  push:
  workflow_dispatch:
    inputs:
      deploy: { type: boolean }
jobs:
  good:
    runs-on: ubuntu-latest
    outputs: { word: "${{ steps.s.outputs.word }}" }
    steps:
      - id: s
        run: echo word=made >> "$GITHUB_OUTPUT"
  bad:
    runs-on: ubuntu-latest
    outputs: { word: "${{ steps.s.outputs.word }}" }
    steps:
      - id: s
        run: echo word=before >> "$GITHUB_OUTPUT"
      - run: exit 1
  after-bad:
    runs-on: ubuntu-latest
    needs: bad
    steps: [{ run: "true" }]
  left-out:
    runs-on: ubuntu-latest
    if: vars.MISSING
    steps: [{ run: "true" }]
  let-through:
    runs-on: ubuntu-latest
    continue-on-error: true
    steps: [{ run: "exit 1" }]
"#,
    );
    for (n, (needs, condition, _)) in cases.iter().enumerate() {
        workflow.push_str(&format!(
            r#"  case-{n}:
    runs-on: ubuntu-latest
    needs: [{needs}]
    strategy: {{ matrix: {{ os: [linux] }} }}
    env: {{ PLACE: "${{{{ matrix.os }}}} in ${{{{ vars.REGION }}}}" }}
    steps: [{{ run: "true" }}]
"#
        ));
        if !condition.is_empty() {
            workflow.push_str(&format!(
                "    if: {}\n",
                serde_json::to_string(condition).unwrap()
            ));
        }
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        assert_eq!(ran.pipeline.status, "failed", "{runner}: {:?}", ran.jobs);
        for (n, (needs, condition, runs)) in cases.iter().enumerate() {
            let status = &ran.jobs[&format!("case-{n} [os=linux]")].status;
            if status != if *runs { "success" } else { "skipped" } {
                wrong.push(format!(
                    "{runner}: needs [{needs}], if `{condition}`: {status}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_6adb59b00426: `steps.<id>.*` of an action the engine runs itself. The
/// steps after a cache ask whether it was there (`cache-hit`), which is how a
/// workflow leaves an installation out; it was always empty, so nothing ever was.
/// Whoever decides the cache's `if:`, and on either runner: `'true'` when the key
/// was found, `''` when it was not or the action was left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_reads_whether_the_cache_was_there_on_both_runners() {
    // The cache's `if:`, whether it holds.
    let cases = [
        ("", true),
        ("github.ref_name == 'main'", true),
        ("matrix.os == 'linux'", true),
        ("steps.before.outputs.take == 'yes'", true),
        ("github.ref_name == 'other'", false),
        ("matrix.os == 'mac'", false),
        ("steps.before.outputs.take == 'no'", false),
    ];
    let mut workflow = String::from("on: push\njobs:\n");
    for (n, (condition, _)) in cases.iter().enumerate() {
        for (job, needs) in [("save", String::new()), ("use", format!("save-{n}"))] {
            let condition = if condition.is_empty() {
                String::new()
            } else {
                format!("\n        if: {condition}")
            };
            workflow.push_str(&format!(
                r#"  {job}-{n}:
    runs-on: ubuntu-latest
    needs: [{needs}]
    strategy: {{ matrix: {{ os: [linux] }} }}
    steps:
      - id: source
        uses: actions/checkout@v4
      - id: before
        run: echo take=yes >> "$GITHUB_OUTPUT"
      - id: kept
        uses: actions/cache@v4{condition}
        with: {{ path: kept, key: "case-{n}" }}
      - if: steps.kept.outputs.cache-hit != 'true'
        run: mkdir -p kept && echo installed > kept/file && echo "installing"
      - id: published
        uses: actions/upload-artifact@v4
        with: {{ path: kept, name: "{job}-{n}" }}
      - env: {{ HIT: "${{{{ steps.kept.outputs.cache-hit }}}}" }}
        run: |
          echo "hit [$HIT] cache [${{{{ steps.kept.outcome }}}}/${{{{ steps.kept.conclusion }}}}]"
          echo "others [${{{{ steps.source.outcome }}}}/${{{{ steps.published.outcome }}}}]"
"#
            ));
        }
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        for (n, (condition, holds)) in cases.iter().enumerate() {
            for (job, hit) in [("save", false), ("use", *holds)] {
                let log = ran.log(&format!("{job}-{n} [os=linux]"));
                let outcome = if *holds { "success" } else { "skipped" };
                let expected = [
                    format!(
                        "hit [{}] cache [{outcome}/{outcome}]",
                        if hit { "true" } else { "" }
                    ),
                    "others [success/success]".to_owned(),
                ];
                let said = |line: &str| log.lines().any(|said| said == line);
                if !expected.iter().all(|line| said(line)) || said("installing") == hit {
                    wrong.push(format!("{runner}, {job}, if `{condition}`:\n{log}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
