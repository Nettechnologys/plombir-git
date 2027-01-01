//! card_c8b3fa9f0ebc: the step model on the runner API.
//!
//! A job translated from an Actions workflow runs its steps one by one, and an
//! external runner reports each of them. A runner built before the step model
//! would read such a job through the fields it knows — the flat `script` — and
//! run it as one program with every step's policy gone, so it is never handed
//! one: it is told why, and the job waits for a runner that can run it.

use axum::http::StatusCode;
use sea_orm::ConnectionTrait as _;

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
        None,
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

/// Ask for work that is there, or is refused: the answer comes at once.
async fn poll(base: &str, seeded: &Seeded, protocol: Option<&str>) -> reqwest::Response {
    poll_for(base, seeded, protocol, 30).await
}

async fn poll_for(
    base: &str,
    seeded: &Seeded,
    protocol: Option<&str>,
    seconds: u8,
) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/runners/{}/jobs/poll?timeout={seconds}",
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

/// card_19199d89beca: a runner is told whose tool cache a job uses and whose tools
/// a new one begins with, and neither for a job that keeps none.
#[tokio::test]
async fn a_job_names_the_default_branch_beside_its_own_tool_cache() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "tools").await;
    for (ref_name, told) in [
        ("refs/heads/feature", Some("refs/heads/feature")),
        ("refs/tags/v1", None),
    ] {
        db.execute_unprepared(&format!("UPDATE pipelines SET ref_name = '{ref_name}'"))
            .await
            .unwrap();
        job(&db, seeded.stage_id, ref_name, &[]).await;
        let response = poll(&base, &seeded, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(body["tool_cache_ref"].as_str(), told, "{body}");
        let default = body["tool_cache_default_ref"].as_str();
        assert_eq!(default, told.map(|_| "refs/heads/main"), "{body}");
    }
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
        None,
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
        // It takes no room from them, and the job does not fail for it.
        "environment.url": "-".repeat(limit),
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
    assert_eq!(outputs.len(), 3);
    assert_eq!(stored.environment_url, None);
    let log = log_of(&db, job_id).await;
    assert!(
        log.contains("environment.url was not kept: an address may have at most 2048 bytes"),
        "{log}"
    );
    assert!(outputs["token"].starts_with("t="));
    assert!(
        !outputs["token"].contains(&job_token),
        "an output is masked like a log: {}",
        outputs["token"]
    );
}

/// An engine that skips every held job it is asked about, as the real one does
/// with a job that depends on a failed one, but fails this many times first.
struct SkippingEngine {
    left: std::sync::atomic::AtomicUsize,
    /// It is the database that fails, and not the job.
    database: std::sync::atomic::AtomicBool,
}

impl SkippingEngine {
    fn failing(times: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            left: times.into(),
            database: false.into(),
        })
    }

    /// Fail this many more times from here on, for the job or for the database.
    fn fail(&self, times: usize, database: bool) {
        use std::sync::atomic::Ordering;
        self.database.store(database, Ordering::SeqCst);
        self.left.store(times, Ordering::SeqCst);
    }
}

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
        _repo_path: &'a std::path::Path,
        job: &'a rg_db::entities::pipeline_job::Model,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = anyhow::Result<
                        Vec<rg_db::ops::pipeline_concurrency_ops::EndedPipeline>,
                    >,
                > + Send
                + 'a,
        >,
    > {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            let left = self.left.load(Ordering::SeqCst);
            if left > 0 {
                self.left.store(left - 1, Ordering::SeqCst);
                if self.database.load(Ordering::SeqCst) {
                    let error = sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
                        "server at 10.0.0.7 has gone away".into(),
                    ));
                    return Err(anyhow::Error::from(error).context("db: get stage"));
                }
                anyhow::bail!("the condition cannot be read");
            }
            let ended = rg_db::ops::pipeline_condition_ops::settle_held_job(
                db,
                job,
                "skipped",
                "Skipped\n",
            )
            .await?;
            let ended = ended.map(
                |pipeline| rg_db::ops::pipeline_concurrency_ops::EndedPipeline {
                    pipeline,
                    by_its_last_job: true,
                },
            );
            Ok(ended.into_iter().collect())
        })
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

/// A pipeline whose only runnable job has just failed, and the two held jobs of
/// the two stages after it. No runner asks for work after that.
async fn chain_after_a_failure(
    suffix: &str,
    engine: std::sync::Arc<SkippingEngine>,
) -> (String, rg_db::DatabaseConnection, Seeded, Vec<i64>) {
    use rg_db::ops::{pipeline_condition_ops, pipeline_ops};

    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        ci_engine: Some(engine),
        ..StateOverrides::default()
    })
    .await;
    let seeded = seed(&base, &db, suffix).await;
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
    (base, db, seeded, waiting)
}

async fn statuses(db: &rg_db::DatabaseConnection, jobs: &[i64]) -> Vec<String> {
    let mut statuses = Vec::new();
    for id in jobs {
        let job = rg_db::ops::pipeline_ops::get_job(db, *id).await;
        statuses.push(job.unwrap().unwrap().status);
    }
    statuses
}

async fn pipeline_status(db: &rg_db::DatabaseConnection, seeded: &Seeded) -> String {
    rg_db::ops::pipeline_ops::get_pipeline(db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .status
}

/// The state of a server whose jobs run on external runners, for its regular
/// pass.
fn external_runner_state(
    db: &rg_db::DatabaseConnection,
    scratch: &tempfile::TempDir,
    engine: std::sync::Arc<SkippingEngine>,
) -> rg_http::AppState {
    let mut state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    state.external_runners = true;
    state.ci_engine = engine;
    state
}

/// card_5f0a65b5ef3e: what the last finish could not decide is decided by the
/// server's regular pass, though no runner ever asks for work again.
#[tokio::test]
async fn a_pipeline_ends_without_a_poll_after_the_last_finish_failed_to_settle_it() {
    use rg_http::api::runners::{
        settle_jobs_without_a_poll, UnsettledJobs, UNSETTLED_JOB_DEADLINE,
    };

    let engine = SkippingEngine::failing(1);
    let (_, db, seeded, waiting) = chain_after_a_failure("nopoll", engine.clone()).await;
    assert_eq!(statuses(&db, &waiting).await, ["pending", "pending"]);
    assert_eq!(pipeline_status(&db, &seeded).await, "running");

    let scratch = tempfile::tempdir().unwrap();
    let state = external_runner_state(&db, &scratch, engine);
    settle_jobs_without_a_poll(&state, &mut UnsettledJobs::new(), UNSETTLED_JOB_DEADLINE).await;

    assert_eq!(statuses(&db, &waiting).await, ["skipped", "skipped"]);
    assert_eq!(pipeline_status(&db, &seeded).await, "failed");
}

/// card_ee2fac248dc5: no runner has the label a push leaves empty, so none may
/// ever ask for that job. It fails without one, and its neighbour still waits
/// for a runner of its own; the other variant of its matrix is canceled under
/// `strategy.fail-fast` (W18E-R3) before a runner takes it.
#[tokio::test]
async fn a_job_whose_label_is_empty_does_not_wait_for_a_runner() {
    use rg_http::api::runners::{
        settle_jobs_without_a_poll, UnsettledJobs, UNSETTLED_JOB_DEADLINE,
    };

    const WORKFLOW: &str = "on:
  push:
  workflow_dispatch:
    inputs:
      where:
        type: string
jobs:
  probe:
    runs-on: ${{ inputs.where }}
    steps:
      - run: echo ran
  shard:
    strategy:
      matrix:
        where: [ubuntu-latest, '']
    runs-on: ${{ matrix.where }}
    steps:
      - run: echo ran
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo ran
";
    let (db, dir) = crate::common::setup_test_db().await;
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
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (token, _) = register_full(&base, "ran", "ran@example.com").await;
    for (path, body) in [
        ("", serde_json::json!({ "name": "ci" })),
        (
            "/ran/ci/contents/.gitea/workflows/ci.yml",
            serde_json::json!({ "branch": "main", "content": WORKFLOW, "message": "ci" }),
        ),
    ] {
        let answered = reqwest::Client::new()
            .post(format!("{base}/api/v1/repos{path}"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(answered.status().is_success(), "{path}: {answered:?}");
    }

    use rg_db::entities::pipeline_job;
    use sea_orm::EntityTrait;
    // The hook that writes the pipeline outlives the answer to the push.
    let started = std::time::Instant::now();
    while pipeline_job::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .is_empty()
    {
        assert!(started.elapsed().as_secs() < 60, "no pipeline");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    settle_jobs_without_a_poll(&state, &mut UnsettledJobs::new(), UNSETTLED_JOB_DEADLINE).await;

    let jobs = pipeline_job::Entity::find().all(&db).await.unwrap();
    let job = |name: &str| jobs.iter().find(|job| job.name == name).unwrap();
    let log = crate::runner_lost_job_tests::job_log(&db, job("ci/probe").id).await;
    assert_eq!(job("ci/probe").status, "failed", "{log}");
    assert!(log.contains("`runs-on`"), "{log}");
    assert!(log.contains("`inputs.where`"), "{log}");
    assert_eq!(job("ci/test").status, "pending");
    assert_eq!(job("ci/shard [where=]").status, "failed");
    assert_eq!(job("ci/shard [where=ubuntu-latest]").status, "canceled");
}

/// The other half of card_5f0a65b5ef3e: a job that can never be decided fails
/// with the reason once its time is over, and not before.
#[tokio::test]
async fn a_job_that_cannot_be_decided_fails_after_the_deadline() {
    use rg_http::api::runners::{
        settle_jobs_without_a_poll, UnsettledJobs, UNSETTLED_JOB_DEADLINE,
    };

    let engine = SkippingEngine::failing(usize::MAX);
    let (_, db, seeded, waiting) = chain_after_a_failure("deadline", engine.clone()).await;
    let scratch = tempfile::tempdir().unwrap();
    let state = external_runner_state(&db, &scratch, engine.clone());
    let mut since = UnsettledJobs::new();
    for _ in 0..3 {
        settle_jobs_without_a_poll(&state, &mut since, UNSETTLED_JOB_DEADLINE).await;
    }
    assert_eq!(
        statuses(&db, &waiting).await,
        ["pending", "pending"],
        "its time is not over"
    );

    // Once more for the first job; the one after it can be decided.
    engine.fail(1, false);
    settle_jobs_without_a_poll(&state, &mut since, std::time::Duration::ZERO).await;

    assert_eq!(statuses(&db, &waiting).await, ["failed", "skipped"]);
    assert_eq!(pipeline_status(&db, &seeded).await, "failed");
    let log = crate::runner_lost_job_tests::job_log(&db, waiting[0]).await;
    assert!(log.contains("the condition cannot be read"), "{log}");
}

/// W15S-R3: a database that is out of order says nothing about the job, however
/// long it is so. The job is settled once the database answers.
#[tokio::test]
async fn an_error_of_the_database_never_fails_a_job() {
    use rg_http::api::runners::{settle_jobs_without_a_poll, UnsettledJobs};
    use std::time::Duration;

    let engine = SkippingEngine::failing(1);
    let (_, db, seeded, waiting) = chain_after_a_failure("dberror", engine.clone()).await;
    let scratch = tempfile::tempdir().unwrap();
    let state = external_runner_state(&db, &scratch, engine.clone());
    let mut known = UnsettledJobs::new();
    engine.fail(usize::MAX, true);
    for _ in 0..4 {
        settle_jobs_without_a_poll(&state, &mut known, Duration::ZERO).await;
    }
    assert_eq!(statuses(&db, &waiting).await, ["pending", "pending"]);
    assert_eq!(
        crate::runner_lost_job_tests::job_log(&db, waiting[0]).await,
        ""
    );

    engine.fail(0, false);
    settle_jobs_without_a_poll(&state, &mut known, Duration::ZERO).await;
    assert_eq!(statuses(&db, &waiting).await, ["skipped", "skipped"]);
    assert_eq!(pipeline_status(&db, &seeded).await, "failed");
}

/// W15S-R3: the time a job has is made up of the time between passes that found
/// the job itself at fault. The database fails in three places here: where the
/// job is decided, where the jobs of its repository are listed, and where the
/// repositories are. None of them counts, and none makes the time start anew.
#[tokio::test]
async fn the_time_of_a_job_stands_still_while_the_database_fails() {
    use rg_http::api::runners::{
        settle_jobs_without_a_poll, UnsettledJobs, UNSETTLED_JOB_DEADLINE,
    };
    use sea_orm::ConnectionTrait;
    use std::time::Duration;

    const COUNTED: Duration = Duration::from_millis(500);

    for fault in ["the decision", "pipeline_stages", "pipeline_jobs"] {
        let engine = SkippingEngine::failing(usize::MAX);
        let suffix = format!("still-{}", fault.replace([' ', '_'], "-"));
        let (_, db, _, waiting) = chain_after_a_failure(&suffix, engine.clone()).await;
        let scratch = tempfile::tempdir().unwrap();
        let state = external_runner_state(&db, &scratch, engine.clone());
        let mut known = UnsettledJobs::new();
        let table = fault.starts_with("pipeline_").then_some(fault);

        let begun = tokio::time::Instant::now();
        settle_jobs_without_a_poll(&state, &mut known, UNSETTLED_JOB_DEADLINE).await;
        tokio::time::sleep(COUNTED).await;
        settle_jobs_without_a_poll(&state, &mut known, UNSETTLED_JOB_DEADLINE).await;
        // At least `COUNTED` has been counted, and at most this.
        let at_most = begun.elapsed();

        if let Some(table) = table {
            db.execute_unprepared(&format!("ALTER TABLE {table} RENAME TO away"))
                .await
                .unwrap();
        } else {
            engine.fail(usize::MAX, true);
        }
        settle_jobs_without_a_poll(&state, &mut known, UNSETTLED_JOB_DEADLINE).await;
        tokio::time::sleep(at_most).await;
        if let Some(table) = table {
            db.execute_unprepared(&format!("ALTER TABLE away RENAME TO {table}"))
                .await
                .unwrap();
        }
        engine.fail(usize::MAX, false);
        settle_jobs_without_a_poll(&state, &mut known, at_most + Duration::from_millis(1)).await;
        assert_eq!(
            statuses(&db, &waiting).await,
            ["pending", "pending"],
            "{fault}: the outage was counted"
        );

        engine.fail(1, false);
        settle_jobs_without_a_poll(&state, &mut known, COUNTED).await;
        assert_eq!(
            statuses(&db, &waiting).await,
            ["failed", "skipped"],
            "{fault}: what was counted before the outage is forgotten"
        );
        let log = crate::runner_lost_job_tests::job_log(&db, waiting[0]).await;
        assert!(log.contains("the condition cannot be read"), "{log}");
    }
}

/// card_e023d09c6342: the end of the last job that could run ends the pipeline.
/// What is left waits only to be skipped, one stage after another, and a runner
/// that stops after its job never asks again. The page shows those stages as
/// skipped, not as passed.
#[tokio::test]
async fn the_last_finish_skips_what_depended_on_the_failure() {
    let (base, db, seeded, waiting) =
        chain_after_a_failure("chain", SkippingEngine::failing(0)).await;

    assert_eq!(statuses(&db, &waiting).await, ["skipped", "skipped"]);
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
        None,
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
        None,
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
        None,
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

/// card_281ac9c66bdf: a runner that runs jobs only in containers names the labels it
/// has an image for, and is handed the jobs that ask for one. It is told what a job
/// asks for, and the job's own image stays unnamed. A job of another label waits.
#[tokio::test]
async fn a_containers_only_runner_is_handed_the_jobs_of_labels_with_an_image() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "labelled").await;
    let ask = async |images: Option<&str>| {
        let request = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/runners/{}/jobs/poll?timeout=1",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
            .header("x-plombir-git-runner-containers-only", "true");
        let request = match images {
            Some(images) => request.header("x-plombir-git-runner-image-labels", images),
            None => request,
        };
        request.send().await.expect("poll")
    };
    let mut jobs = Vec::new();
    for (name, tags) in [
        ("other", r#"["linux"]"#),
        ("ubuntu", r#"["linux", "Docker"]"#),
    ] {
        let id = job(&db, seeded.stage_id, name, &["One"]).await;
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET tags = '{tags}' WHERE id = {id}"
        ))
        .await
        .unwrap();
        jobs.push(id);
    }
    db.execute_unprepared(&format!(
        "UPDATE runners SET labels = '[\"linux\", \"docker\"]' WHERE id = {}",
        seeded.runner_id
    ))
    .await
    .unwrap();

    for images in [None, Some("true"), Some(r#"["windows"]"#)] {
        assert_eq!(
            ask(images).await.status(),
            StatusCode::NO_CONTENT,
            "{images:?}"
        );
    }
    let response = ask(Some(r#"["DOCKER"]"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(jobs[1]), "{body}");
    assert_eq!(body["tags"], serde_json::json!(["linux", "Docker"]));
    assert!(body["image"].is_null(), "{body}");

    let waiting = rg_db::ops::pipeline_ops::get_job_log_slice(&db, jobs[0], 0, 200_000)
        .await
        .unwrap()
        .unwrap();
    let waiting = waiting.content.unwrap_or_default();
    assert!(waiting.contains("(label_images)"), "{waiting}");
}

/// card_ab2bedfb9fe3: a runner that runs jobs only in containers says so with its
/// poll, and is not handed a job without an image, whatever that is made of. The
/// job waits, and its log says why and what to do, once. A job behind it that
/// names an image is not held up, and a runner without the setting takes the rest.
#[tokio::test]
async fn a_containers_only_runner_is_handed_only_jobs_with_an_image() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "contained").await;
    let ask = |protocol: &'static str, seconds: u8| {
        let (base, seeded) = (&base, &seeded);
        async move {
            reqwest::Client::new()
                .get(format!(
                    "{base}/api/v1/runners/{}/jobs/poll?timeout={seconds}",
                    seeded.runner_id
                ))
                .bearer_auth(&seeded.runner_token)
                .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, protocol)
                .header("x-plombir-git-runner-containers-only", "true")
                .send()
                .await
                .expect("poll")
        }
    };
    let script = job(&db, seeded.stage_id, "script", &[]).await;
    let steps = job(&db, seeded.stage_id, "steps", &["One"]).await;
    rg_db::ops::pipeline_step_ops::set_job_context(
        &db,
        steps,
        r#"{"services":[{"key":"db","image":"postgres:16"}]}"#,
    )
    .await
    .unwrap();
    let elsewhere = job(&db, seeded.stage_id, "elsewhere", &[]).await;
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET tags = '[\"windows\"]' WHERE id = {elsewhere}"
    ))
    .await
    .unwrap();

    // What an interrupted attempt has left stands before the notice.
    rg_db::ops::pipeline_ops::append_job_log(&db, steps, &"attempt 1\n".repeat(10_000))
        .await
        .unwrap();

    for _ in 0..2 {
        assert_eq!(ask("10", 5).await.status(), StatusCode::NO_CONTENT);
    }
    let log = |id: i64| {
        let db = &db;
        async move {
            rg_db::ops::pipeline_ops::get_job_log_slice(db, id, 0, 200_000)
                .await
                .unwrap()
                .unwrap()
                .content
                .unwrap_or_default()
        }
    };
    for id in [script, steps] {
        let stored = rg_db::ops::pipeline_ops::get_job(&db, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.status.as_str(), stored.runner_id),
            ("pending", None)
        );
        let log = log(id).await;
        assert_eq!(log.matches("`runner-contained`").count(), 1, "{log}");
        assert!(
            log.contains("`image:`") && log.contains("containers_only"),
            "{log}"
        );
    }
    assert_eq!(
        log(elsewhere).await,
        "",
        "a job for the labels of another runner is none of its business"
    );

    let in_a_container = async |name: &str, services: bool| {
        let id = job(&db, seeded.stage_id, name, &["One"]).await;
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET image = 'alpine:3.20' WHERE id = {id}"
        ))
        .await
        .unwrap();
        if services {
            let context = r#"{"services":[{"key":"db","image":"postgres:16"}]}"#;
            rg_db::ops::pipeline_step_ops::set_job_context(&db, id, context)
                .await
                .unwrap();
        }
        id
    };
    // Behind a job in a container that this runner is too old for there is one
    // without an image again.
    let newer = in_a_container("newer", true).await;
    let behind = job(&db, seeded.stage_id, "behind", &[]).await;
    let response = ask("1", 30).await;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'canceled' WHERE id IN ({newer}, {behind})"
    ))
    .await
    .unwrap();

    let contained = in_a_container("contained", false).await;
    let response = ask("10", 30).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(contained), "{body}");

    let response = poll(&base, &seeded, Some("10")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(script), "{body}");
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

/// card_f0006aad6f01: the language of `if:` in a job and in a step, on both
/// runners: a step or a job runs exactly when GitHub would run it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_condition_reads_as_on_github_on_both_runners() {
    let of_a_step = [
        ("steps.write.outputs.version > 9", true),
        ("steps.write.outputs.VERSION == '18'", true),
        ("steps.Write.outcome == 'success'", true),
        ("steps.write.outputs.version < '9'", true),
        ("steps.write.outputs.nobody == null", true),
        ("github['ref_name'] == 'main'", true),
        ("env['COUNT'] >= 3 == true", true),
        ("contains(steps.*.outputs.version, '18')", true),
        ("contains(steps.*.outcome, 'failure')", false),
        ("contains(needs.*.result, 'success')", true),
        (
            "contains(fromJSON('[\"push\", \"tag\"]'), github.event_name)",
            true,
        ),
        ("fromJSON(steps.write.outputs.list)[1] == 'b'", true),
        ("format('{0}-{1}', github.ref_name, 5) == 'main-5'", true),
        ("join(needs.*.outputs.version, '-') == '18'", true),
        ("case(github.ref_name == 'dev', 1, 2) == 2", true),
        ("0", false),
        ("'x' < 1", false),
    ];
    let of_a_job = [
        ("needs.first.outputs.version > 9", true),
        ("needs.first.outputs.VERSION == '18'", true),
        ("needs['first'].result == 'success'", true),
        ("!contains(needs.*.result, 'failure')", true),
        ("always() && contains(needs.*.result, 'failure')", false),
        ("fromJSON(needs.first.outputs.list)[0] == 'a'", true),
        ("fromJSON(needs.first.outputs.version) <= 17", false),
    ];
    let quoted = |condition: &str| serde_json::json!(condition).to_string();
    let mut workflow = String::from(
        r#"on: push
jobs:
  first:
    outputs:
      version: ${{ steps.write.outputs.version }}
      list: ${{ steps.write.outputs.list }}
    steps:
      - id: write
        run: |
          echo version=18 >> "$GITHUB_OUTPUT"
          echo 'list=["a", "b"]' >> "$GITHUB_OUTPUT"
  steps:
    needs: first
    env: { COUNT: 3 }
    steps:
      - id: write
        run: |
          echo version=18 >> "$GITHUB_OUTPUT"
          echo 'list=["a", "b"]' >> "$GITHUB_OUTPUT"
"#,
    );
    for (n, (condition, _)) in of_a_step.iter().enumerate() {
        let condition = quoted(condition);
        workflow.push_str(&format!(
            "      - if: {condition}\n        run: echo ran-{n}-\n"
        ));
    }
    for (n, (condition, _)) in of_a_job.iter().enumerate() {
        let condition = quoted(condition);
        workflow.push_str(&format!(
            "  job-{n}:\n    needs: first\n    if: {condition}\n    steps:\n      - run: echo\n"
        ));
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        let log = ran.log("steps");
        for (n, (condition, runs)) in of_a_step.iter().enumerate() {
            if log.lines().any(|line| line == format!("ran-{n}-")) != *runs {
                wrong.push(format!("{runner}, a step: {condition} is not {runs}"));
            }
        }
        for (n, (condition, runs)) in of_a_job.iter().enumerate() {
            let status = ran.jobs[&format!("job-{n}")].status.as_str();
            if status != if *runs { "success" } else { "skipped" } {
                wrong.push(format!(
                    "{runner}, a job: {condition} is not {runs}: {status}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_f0006aad6f01: a matrix value has the type the workflow gives it, in the
/// `if:` of a job — answered with the graph or once the needed jobs ended — and
/// in that of a built-in action. What it keeps from running for its type alone
/// says so in the job's log, and how to write it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_matrix_value_keeps_its_type_in_a_condition_on_both_runners() {
    let cases = [
        ("true", "matrix.on", true, ""),
        ("true", "matrix.on == true", true, ""),
        (
            "true",
            "matrix.on == 'true'",
            false,
            "write `matrix.on` or `matrix.on == true`",
        ),
        ("false", "!matrix.on", true, ""),
        (
            "false",
            "matrix.on == 'false'",
            false,
            "write `!matrix.on` or `matrix.on == false`",
        ),
        ("false", "matrix.on", false, ""),
        ("'true'", "matrix.on == 'true'", true, ""),
        (
            "'true'",
            "matrix.on == true",
            false,
            "write `matrix.on == 'true'`",
        ),
        ("'false'", "matrix.on", true, ""),
        (
            "0",
            "matrix.on",
            false,
            "`matrix.on` is the number 0, which counts as false",
        ),
        ("18", "matrix.on == 18", true, ""),
        ("18", "matrix.on == '18'", true, ""),
        ("18", "matrix['ON'] > 9", true, ""),
        ("linux", "matrix.on == 'mac'", false, ""),
    ];
    let mut workflow = String::from("on: push\njobs:\n  first:\n    steps:\n      - run: echo\n");
    for (n, (value, condition, _, _)) in cases.iter().enumerate() {
        let matrix = format!("    strategy: {{ matrix: {{ on: [{value}] }} }}\n");
        let condition = serde_json::json!(condition);
        for (job, needs) in [("now", ""), ("held", "    needs: first\n")] {
            // The condition reads the status functions of a held job too.
            let condition = match needs {
                "" => condition.to_string(),
                _ => serde_json::json!(format!(
                    "always() && ({})",
                    condition.as_str().unwrap_or_default()
                ))
                .to_string(),
            };
            workflow.push_str(&format!(
                "  {job}-{n}:\n{needs}    if: {condition}\n{matrix}    steps:\n      - run: echo\n"
            ));
        }
        for (job, before) in [("fixed", ""), ("late", " && steps.s.outcome == 'success'")] {
            let condition = serde_json::json!(format!(
                "({}){before}",
                condition.as_str().unwrap_or_default()
            ));
            workflow.push_str(&format!(
                r#"  {job}-{n}:
{matrix}    steps:
      - id: s
        run: echo built > file
      - if: {condition}
        uses: actions/upload-artifact@v4
        with: {{ name: {job}-{n}, path: file }}
"#
            ));
        }
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        let artifacts = ran.artifacts().await;
        for (n, (value, condition, runs, hint)) in cases.iter().enumerate() {
            for job in ["now", "held", "fixed", "late"] {
                let at = format!("{runner}, {job}: [{value}] {condition}");
                let name = format!("{job}-{n} [on={}]", value.trim_matches('\''));
                let (did, log) = match ran.jobs.get(&name) {
                    Some(row) if matches!(job, "now" | "held") => {
                        (row.status == "success", row.log.clone().unwrap_or_default())
                    }
                    Some(_) => (artifacts.contains(&format!("{job}-{n}")), ran.log(&name)),
                    None => panic!("no {name} in {:?}", ran.jobs.keys()),
                };
                if did != *runs {
                    wrong.push(format!("{at}: ran {did}"));
                }
                let told = log.contains("A matrix value has the type the workflow gives it");
                if told == hint.is_empty() || !log.contains(hint) {
                    wrong.push(format!("{at}: its log says {log:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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
    // What no workflow could say before.
    let waits = |case: &'static str, fields: serde_json::Value| {
        (
            case,
            step(fields),
            serde_json::json!({ "secrets": [] }),
            10,
            "",
        )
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
        (
            "variable-in-a-script",
            step(serde_json::json!({
                "run": "echo 1",
                "reads_env": { "run": [{ "env": { "name": "A", "declared": [] } }] },
            })),
            serde_json::json!({ "secrets": [] }),
            2,
            "${{ env.* }} in the steps Build was the workflow's own env:",
        ),
        waits(
            "number",
            serde_json::json!({ "condition": "env.COUNT > 9" }),
        ),
        waits(
            "filter",
            serde_json::json!({ "condition": "contains(needs.*.result, 'failure')" }),
        ),
        waits(
            "step-in-another-case",
            serde_json::json!({ "id": "made", "condition": "steps.Made.outcome == 'success'" }),
        ),
        waits(
            "step-in-another-case-in-a-script",
            serde_json::json!({ "id": "made", "run": "echo ${{ steps.MADE.outcome }}" }),
        ),
        asks("no-such-step", "steps.other.outcome == 'success'", ""),
        (
            "another-case-in-a-text",
            step(serde_json::json!({
                "id": "made",
                "condition": "env.A == 'steps.MADE.outcome'",
                "run": "echo steps.MADE.outcome",
            })),
            serde_json::json!({ "secrets": [] }),
            2,
            "",
        ),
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

/// A variable of the job names a needed job in another case than it is declared
/// in: an older runner would read it as empty, and the job waits for a newer one.
#[tokio::test]
async fn a_variable_that_names_a_job_in_another_case_waits_for_a_newer_runner() {
    use sea_orm::ConnectionTrait;

    let (base, db) = spawn_test_app_with_db().await;
    for (case, named, takes) in [("other", "Build", 10), ("same", "build", 9)] {
        for protocol in [9, 10] {
            let seeded = seed(&base, &db, &format!("needs-{case}-{protocol}")).await;
            let job_id = job(&db, seeded.stage_id, case, &["Ship"]).await;
            db.execute_unprepared(&format!(
                "UPDATE pipeline_jobs SET variables = \
                 '{{\"RES\":\"${{{{ needs.{named}.result }}}}\"}}' WHERE id = {job_id}"
            ))
            .await
            .unwrap();
            let context = r#"{"secrets":[],"needs":{"build":"build"}}"#;
            rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, context)
                .await
                .unwrap();
            let handed = poll(&base, &seeded, Some(&protocol.to_string())).await;
            let expected = if protocol < takes {
                StatusCode::UPGRADE_REQUIRED
            } else {
                StatusCode::OK
            };
            assert_eq!(handed.status(), expected, "{case} on {protocol}");
        }
    }
}

/// A job with a step that reads what only a runner of today tells it.
async fn job_an_older_runner_does_otherwise(
    db: &rg_db::DatabaseConnection,
    stage_id: i64,
    name: &str,
) -> i64 {
    let job_id = job(db, stage_id, name, &[]).await;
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
        db,
        job_id,
        &steps.to_string(),
        &["Build".to_string()],
    )
    .await
    .unwrap();
    rg_db::ops::pipeline_step_ops::set_job_context(db, job_id, &context.to_string())
        .await
        .unwrap();
    job_id
}

/// Once the log of a job is deleted for its age, nothing its runner still sends brings
/// one back: neither text nor none, nor a report that repeats itself.
#[tokio::test]
async fn a_late_runner_brings_no_deleted_log_back() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "late-log").await;
    let job_id = job_an_older_runner_does_otherwise(&db, seeded.stage_id, "late").await;
    let handed = poll(&base, &seeded, Some("8")).await;
    assert_eq!(handed.status(), StatusCode::OK);
    let report = |what: &str| {
        reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/{what}",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
    };
    let end = serde_json::json!({ "status": "success", "exit_code": 0 });
    let finished = report("finish").json(&end).send().await.unwrap();
    assert_eq!(finished.status(), StatusCode::OK);
    let before = (chrono::Utc::now() + chrono::Duration::days(1)).naive_utc();
    let log = rg_db::ops::ci_log_retention_ops::remove_log(&db, job_id, before, || false);
    assert!(log.await.unwrap(), "the job had a log");

    let row = || async {
        let job = rg_db::ops::pipeline_ops::get_job(&db, job_id).await;
        let job = job.unwrap().unwrap();
        (job.log_removed_at, job.log_length, job.log)
    };
    let deleted = row().await;
    assert!(deleted.0.is_some());
    for (mode, text) in [
        ("append", "late\n"),
        ("append", ""),
        ("replace", "late\n"),
        ("replace", ""),
    ] {
        let late = report("log").header("x-job-log-mode", mode).body(text);
        let refused = late.send().await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT, "{mode} {text:?}");
        assert_eq!(row().await, deleted, "{mode} {text:?}");
    }
    let repeated = report("finish").json(&end).send().await.unwrap();
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(row().await, deleted);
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
        let job_id = job_an_older_runner_does_otherwise(&db, seeded.stage_id, case).await;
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
    base: String,
    token: String,
    _dir: tempfile::TempDir,
}

impl Ran {
    /// What the API answers the owner of the repository for `path` in it.
    async fn get(&self, path: &str) -> serde_json::Value {
        let answered = reqwest::Client::new()
            .get(format!("{}/api/v1/repos/ran/ci{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), StatusCode::OK, "{path}");
        answered.json().await.unwrap()
    }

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
        use rg_db::entities::ci_cache_entry::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let scope = rg_core::ci_cache::CacheScope::for_pipeline("refs/heads/main", "main");
        Entity::find()
            .filter(Column::RepoId.eq(self.pipeline.repo_id))
            .filter(Column::ScopeHash.eq(scope.own_scope_hash()))
            .filter(Column::CacheKey.eq(key))
            .one(&self.db)
            .await
            .unwrap()
            .is_some()
    }
}

/// Secrets named as the variables `matrix.db`, `matrix.none` and the input `note`
/// are read from.
const LIKE_A_VALUE: [(&str, &str); 4] = [
    ("MATRIX_DB", "s3cr3t-db"),
    ("MATRIX_NONE", "s3cr3t-none"),
    ("INPUT_NOTE", "s3cr3t-note"),
    ("EVENT_INPUT_NOTE", "s3cr3t-event"),
];

/// The repository's variable `PRICE`: a text that spells references.
const LIKE_A_REFERENCE: &str = "5$ ${MATRIX_DB} ${CI_REF_NAME} ${OTHER}";

/// More variables of the repository, for `fromJSON()` to read.
const OF_JSON: [(&str, &str); 2] = [("TARGETS", r#"["eu", "us"]"#), ("COUNT", "3")];

/// Environments of the repository that ask for no approval.
const ENVIRONMENTS: [&str; 2] = ["site", "quiet"];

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

/// [`run_on`] for any event. The repository has the variables `REGION`, `PRICE`
/// ([`LIKE_A_REFERENCE`]) and [`OF_JSON`], the secrets [`LIKE_A_VALUE`] and the
/// environments [`ENVIRONMENTS`].
async fn run_started_by(runner: &str, workflow: &str, started: Started<'_>) -> Ran {
    run_beside_files(runner, &[], workflow, started).await
}

/// [`run_started_by`] in a repository that has `files` as well.
async fn run_beside_files(
    runner: &str,
    files: &[(&str, &str)],
    workflow: &str,
    started: Started<'_>,
) -> Ran {
    run_within(Default::default(), runner, files, workflow, started).await
}

/// [`run_beside_files`] on a server with `limits`.
async fn run_within(
    limits: rg_core::storage_quota::StorageLimits,
    runner: &str,
    files: &[(&str, &str)],
    workflow: &str,
    started: Started<'_>,
) -> Ran {
    run_within_options(limits, false, runner, files, workflow, started).await
}

async fn run_within_options(
    limits: rg_core::storage_quota::StorageLimits,
    docker_enabled: bool,
    runner: &str,
    files: &[(&str, &str)],
    workflow: &str,
    started: Started<'_>,
) -> Ran {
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
            ci_engine: Some(std::sync::Arc::new(
                rg_ci::CiEngine::new().with_storage_limits(limits),
            )),
            storage_limits: Some(limits),
            ..StateOverrides::default()
        },
    );
    state.external_runners = external;
    state.allow_host_runner = !external && !docker_enabled;
    state.docker_enabled = !external && docker_enabled;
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
    let variables = [("REGION", "eu-west"), ("PRICE", LIKE_A_REFERENCE)];
    for (name, value) in variables.into_iter().chain(OF_JSON) {
        let owner = rg_db::ops::ci_variable_ops::Owner::Repository(repo_id);
        rg_db::ops::ci_variable_ops::upsert(&db, owner, name, value, user_id)
            .await
            .unwrap();
    }
    for name in ENVIRONMENTS {
        let now = chrono::Utc::now();
        let environment = rg_db::entities::ci_environment::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: sea_orm::Set(repo_id),
            name: sea_orm::Set(name.to_owned()),
            protected: sea_orm::Set(false),
            required_approvals: sea_orm::Set(1),
            allowed_approver_ids: sea_orm::Set(None),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
        };
        rg_db::ops::ci_environment_ops::create_with_approvers(
            &db,
            Some(user_id),
            environment,
            Vec::new(),
        )
        .await
        .unwrap();
    }
    for (name, value) in LIKE_A_VALUE {
        let stored = reqwest::Client::new()
            .put(format!("{base}/api/v1/repos/ran/ci/actions/secrets/{name}"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "value": value }))
            .send()
            .await
            .unwrap();
        assert_eq!(stored.status(), StatusCode::CREATED, "{name}");
    }
    let file = |content: &str| serde_json::json!({ "branch": "main", "content": content, "message": "ci" });
    let mut requests = files
        .iter()
        .map(|(path, content)| (*path, file(content)))
        .collect::<Vec<_>>();
    requests.push(("/ran/ci/contents/.gitea/workflows/ci.yml", file(workflow)));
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
            None,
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

    // The pipeline of a push is started after its answer, so it may be newer than the
    // one that was asked for next.
    let event = match started {
        Started::Push => "push",
        Started::Dispatch(_) => "workflow_dispatch",
        Started::PullRequest => "pull_request",
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    let (pipeline, jobs) = loop {
        let (pipelines, _) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 10)
                .await
                .unwrap();
        let mut state = format!("no pipeline of `{event}`");
        let of_the_event =
            |pipeline: &rg_db::entities::pipeline::Model| pipeline.trigger_type == event;
        if let Some(pipeline) = pipelines.into_iter().find(of_the_event) {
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
        base,
        token,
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

/// card_8cfdf7c510eb: an `actions/upload-artifact` or an `actions/cache` whose
/// name, key or path a step made unusable fails where it stands, as the action
/// does on GitHub: the job fails, the steps after it are skipped but for those
/// that ask for a failure, and `steps.<id>` says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_built_in_action_a_step_made_unusable_fails_its_job_on_both_runners() {
    // The action's `with:`, and what the log says of it.
    let cases = [
        (
            "upload-artifact",
            r#"name: "${{ env.NOBODY }}", path: out"#,
            "artifact name must contain 1-255 bytes",
        ),
        (
            "upload-artifact",
            r#"name: "${{ env.BAD }}", path: out"#,
            "artifact name 'not:a/name' contains forbidden character",
        ),
        (
            "upload-artifact",
            r#"name: fine, path: "${{ env.NOBODY }}""#,
            "artifact requires 1-64 paths",
        ),
        (
            "cache",
            r#"key: "${{ env.NOBODY }}", path: out"#,
            "cache key must contain 1-512 bytes",
        ),
        (
            "cache",
            r#"key: fine, path: "${{ env.NOBODY }}""#,
            "cache requires 1-64 paths",
        ),
    ];
    let mut workflow = String::from("on: push\njobs:\n");
    for (n, (action, with, _)) in cases.iter().enumerate() {
        for (job, after) in [
            ("last", ""),
            (
                "between",
                r#"      - run: echo "ran after"
      - if: failure()
        run: echo "outcome [${{ steps.built.outcome }}]"
"#,
            ),
        ] {
            workflow.push_str(&format!(
                r#"  {job}-{n}:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p out && echo built > out/file
          echo "BAD=not:a/name" >> "$GITHUB_ENV"
      - id: built
        uses: actions/{action}@v4
        with: {{ {with} }}
{after}"#
            ));
        }
    }
    workflow.push_str(
        r#"  sound:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p out && echo built > out/file
          echo "GOOD=good" >> "$GITHUB_ENV"
      - uses: actions/upload-artifact@v4
        with: { name: "${{ env.GOOD }}", path: out }
"#,
    );
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        assert_eq!(ran.pipeline.status, "failed", "{runner}");
        assert_eq!(ran.jobs["sound"].status, "success", "{runner}");
        let published = ran.artifacts().await;
        assert_eq!(
            published.iter().map(String::as_str).collect::<Vec<_>>(),
            ["good"],
            "{runner}"
        );
        for (n, (action, with, reason)) in cases.iter().enumerate() {
            for job in ["last", "between"] {
                let name = format!("{job}-{n}");
                let log = ran.log(&name);
                let said = log.contains(&format!("actions/{action}@v4 failed: {reason}"));
                let after = job == "last"
                    || log.contains("outcome [failure]") && !log.lines().any(|l| l == "ran after");
                if ran.jobs[&name].status != "failed" || !said || !after {
                    let status = &ran.jobs[&name].status;
                    wrong.push(format!("{runner}, {job} `{with}`: {status}\n{log}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_5bd8b452f677: past `[ci].archive_max_mb` an artifact fails its job, as
/// `actions/upload-artifact` does, and a cache does not, as `actions/cache` does
/// not. The external runner is told the limit with the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_artifact_past_the_limit_fails_the_job_and_a_cache_does_not_on_both_runners() {
    let mut workflow = String::from("on: push\njobs:\n");
    for (job, cache, artifact) in [
        ("neither", "small", "small"),
        ("cache", "large", "small"),
        ("artifact", "small", "large"),
    ] {
        workflow.push_str(&format!(
            r#"  {job}:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: {{ key: "{job}", path: {cache} }}
      - run: |
          mkdir -p small large && echo built > small/file
          head -c 1000000 /dev/zero > large/file
      - uses: actions/upload-artifact@v4
        with: {{ name: "{job}", path: {artifact} }}
"#
        ));
    }
    workflow.push_str(
        r#"  after:
    runs-on: ubuntu-latest
    needs: [artifact]
    steps:
      - run: echo never
"#,
    );
    let limits = rg_core::storage_quota::StorageLimits {
        ci_archive_max_bytes: Some(64 * 1024),
        ..Default::default()
    };
    let past = "is larger than `[ci].archive_max_mb` of the server allows: 0 MiB (65536 bytes)";
    for runner in RUNNERS {
        let ran = run_within(limits, runner, &[], &workflow, Started::Push).await;
        let ended = ["neither", "cache", "artifact", "after"].map(|job| &*ran.jobs[job].status);
        let logs = ["cache", "artifact"].map(|job| ran.log(job));
        let expected = ["success", "success", "failed", "skipped"];
        assert_eq!(ended, expected, "{runner}: {logs:?}");
        assert_eq!(ran.jobs["artifact"].exit_code, Some(1), "{runner}");

        let published = ran.artifacts().await;
        let published: Vec<_> = published.iter().map(String::as_str).collect();
        assert_eq!(published, ["cache", "neither"], "{runner}");
        for (key, kept) in [("neither", true), ("cache", false), ("artifact", false)] {
            assert_eq!(ran.cached(key).await, kept, "{runner}: the cache `{key}`");
        }

        assert!(!ran.log("neither").contains(past), "{runner}");
        let [cache, artifact] = logs;
        assert!(
            cache.contains(&format!("job remains successful: its archive {past}")),
            "{runner}: {cache}"
        );
        let said = format!("The job failed: the archive of its artifact 'artifact' {past}");
        assert!(artifact.contains(&said), "{runner}: {artifact}");
    }
}

/// An artifact that does not fit the quota of the repository fails its job as well.
/// A trailing simple upload fails at end-of-job (and a job that needs it sees
/// `failure()`), while an upload followed by another step runs in place so a
/// subsequent `if: failure()` step in the same job sees the failure (H3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_artifact_past_the_quota_fails_the_job_on_both_runners() {
    let trailing_workflow = r#"on: push
jobs:
  artifact:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: { key: "deps", path: small }
      - run: |
          mkdir -p small large && echo built > small/file
          head -c 1000000 /dev/zero > large/file
      - uses: actions/upload-artifact@v4
        with: { name: "large", path: large }
  after:
    runs-on: ubuntu-latest
    needs: [artifact]
    if: failure()
    steps:
      - run: echo "next-$((1 + 1))"
"#;
    let mid_job_workflow = r#"on: push
jobs:
  artifact:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: { key: "deps", path: small }
      - run: |
          mkdir -p small large && echo built > small/file
          head -c 1000000 /dev/zero > large/file
      - uses: actions/upload-artifact@v4
        with: { name: "large", path: large }
      - if: failure()
        run: echo "same-$((1 + 1))"
  after:
    runs-on: ubuntu-latest
    needs: [artifact]
    if: failure()
    steps:
      - run: echo "next-$((1 + 1))"
"#;
    let limits = rg_core::storage_quota::StorageLimits {
        repo_quota_bytes: Some(512 * 1024),
        ..Default::default()
    };
    for runner in RUNNERS {
        let ran = run_within(limits, runner, &[], trailing_workflow, Started::Push).await;
        let ended = ["artifact", "after"].map(|job| &*ran.jobs[job].status);
        let [log, after] = ["artifact", "after"].map(|job| ran.log(job));
        assert_eq!(ended, ["failed", "success"], "{runner}: {log}\n{after}");
        assert_eq!(ran.jobs["artifact"].exit_code, Some(1), "{runner}");
        let said = "The job failed: its artifact 'large' was not published: ";
        assert!(
            log.contains(said) && log.contains("quota"),
            "{runner}: {log}"
        );
        assert!(after.contains("next-2"), "{runner}: {after}");
        assert!(ran.artifacts().await.is_empty(), "{runner}");
        assert!(!ran.cached("deps").await, "{runner}");

        let ran_mid = run_within(limits, runner, &[], mid_job_workflow, Started::Push).await;
        let ended_mid = ["artifact", "after"].map(|job| &*ran_mid.jobs[job].status);
        let [log_mid, after_mid] = ["artifact", "after"].map(|job| ran_mid.log(job));
        assert_eq!(
            ended_mid,
            ["failed", "success"],
            "{runner}: {log_mid}\n{after_mid}"
        );
        assert!(log_mid.contains("quota"), "{runner}: {log_mid}");
        assert!(
            log_mid.contains("same-2"),
            "{runner}: mid-job upload failure must be visible to following if: failure(): {log_mid}"
        );
        assert!(after_mid.contains("next-2"), "{runner}: {after_mid}");
        assert!(ran_mid.artifacts().await.is_empty(), "{runner}");
        assert!(!ran_mid.cached("deps").await, "{runner}");
    }
}

/// An older runner is not told the limit and sends what it made. The server takes
/// no more than its limit, and the job ends as that runner says it did.
#[tokio::test]
async fn the_server_takes_no_archive_past_its_limit() {
    use sea_orm::ConnectionTrait;

    let (db, dir) = crate::common::setup_test_db().await;
    let limit = 64 * 1024;
    let state = crate::common::build_test_app_state_with(
        db.clone(),
        dir.path().join("repos"),
        StateOverrides {
            storage_limits: Some(rg_core::storage_quota::StorageLimits {
                ci_archive_max_bytes: Some(limit),
                ..Default::default()
            }),
            ..StateOverrides::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let seeded = seed(&base, &db, "limit").await;
    let job_id = job(&db, seeded.stage_id, "leaves", &[]).await;
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET cache_key = 'deps', cache_paths = '[\"out\"]' \
         WHERE id = {job_id}"
    ))
    .await
    .unwrap();
    let handed = poll(&base, &seeded, None).await;
    let handed: serde_json::Value = handed.json().await.unwrap();
    assert_eq!(handed["archive_max_bytes"], limit, "{handed}");
    let started = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);

    let limit = usize::try_from(limit).unwrap();
    for (route, taken) in [
        ("cache", StatusCode::NO_CONTENT),
        ("artifacts/staging", StatusCode::CREATED),
    ] {
        for (size, streamed, expected) in [
            (limit, false, taken),
            (limit + 1, false, StatusCode::PAYLOAD_TOO_LARGE),
            (limit + 1, true, StatusCode::PAYLOAD_TOO_LARGE),
            // Far more than a connection holds: the answer comes during the sending.
            (32 * 1024 * 1024, false, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let bytes = vec![7_u8; size];
            let body = if streamed {
                reqwest::Body::wrap_stream(futures::stream::iter([Ok::<_, std::io::Error>(bytes)]))
            } else {
                bytes.into()
            };
            let answered = reqwest::Client::new()
                .put(format!(
                    "{base}/api/v1/runners/{}/jobs/{job_id}/{route}",
                    seeded.runner_id
                ))
                .bearer_auth(&seeded.runner_token)
                .header("x-cache-key", "deps")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(answered.status(), expected, "{route}: {size} {streamed}");
        }
    }
}

/// card_1e91f4c5275c: an expression of twenty letters puts a megabyte into a
/// step, as often as the step has it. What a step, an action and the job's
/// outputs read together has a limit, on both runners and wherever it is put;
/// past it the step fails and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_step_reads_of_other_steps_has_a_limit_on_both_runners() {
    let times = |count: usize, text: &str| text.repeat(count);
    let left = "${{ steps.make.outputs.big }}";
    let needed = "${{ needs.first.outputs.big }}";
    // An action reads what a step left in `$GITHUB_ENV`.
    let written = "${{ env.SMALL }}";
    // The job, what it has beside `runs-on:`, and its steps after the first.
    let jobs = [
        (
            "script",
            String::new(),
            format!("      - run: \": {}\"\n", times(20, left)),
        ),
        (
            "script-of-a-needed-job",
            String::new(),
            format!("      - run: \": {}\"\n", times(20, needed)),
        ),
        (
            "script-that-reads-env",
            "    env: { SMALL: s }\n".to_owned(),
            format!(
                "      - run: \": ${{{{ env.SMALL }}}} {}\"\n",
                times(20, left)
            ),
        ),
        (
            "variable",
            String::new(),
            format!(
                "      - run: \"true\"\n        env: {{ V: \"{}\" }}\n",
                times(20, left)
            ),
        ),
        (
            "variable-of-variables",
            "    env: { SMALL: s }\n".to_owned(),
            format!(
                "      - run: \"true\"\n        env: {{ V: \"{}\" }}\n",
                times(200, "${{ env.SMALL }}")
            ),
        ),
        (
            "directory",
            String::new(),
            format!(
                "      - run: \"true\"\n        working-directory: \"{}\"\n",
                times(20, left)
            ),
        ),
        (
            "variable-of-the-job",
            format!("    env: {{ V: \"{}\" }}\n", times(20, needed)),
            "      - run: \"true\"\n".to_owned(),
        ),
        (
            "artifact",
            String::new(),
            format!(
                "      - uses: actions/upload-artifact@v4\n        with: {{ name: \"{}\", path: kept }}\n",
                times(200, written)
            ),
        ),
        (
            "cache",
            String::new(),
            format!(
                "      - uses: actions/cache@v4\n        with: {{ key: \"{}\", path: kept }}\n",
                times(200, written)
            ),
        ),
        (
            "outputs",
            format!("    outputs: {{ all: \"{}\" }}\n", times(20, left)),
            "      - run: \"true\"\n".to_owned(),
        ),
    ];
    let make = r#"      - id: make
        run: |
          mkdir -p kept && echo kept > kept/file
          { printf 'big='; head -c 1000000 /dev/zero | tr '\0' x; echo; } >> "$GITHUB_OUTPUT"
          file=ENV; eval "file=\$GITHUB_$file"
          { printf 'SMALL='; head -c 100000 /dev/zero | tr '\0' x; echo; } >> "$file"
"#;
    let mut workflow = format!(
        "on: push\njobs:\n  first:\n    runs-on: ubuntu-latest\n    outputs: {{ big: \"{left}\" }}\n    \
         steps:\n{make}  within:\n    runs-on: ubuntu-latest\n    needs: first\n    steps:\n{make}      \
         - run: \"echo {} | wc -c\"\n",
        times(3, left)
    );
    for (job, keys, steps) in &jobs {
        workflow.push_str(&format!(
            "  {job}:\n    runs-on: ubuntu-latest\n    needs: first\n{keys}    steps:\n{make}{steps}"
        ));
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        let within = ran.log("within");
        if !within.lines().any(|line| line.trim() == "3000001") {
            wrong.push(format!("{runner}, within: {within}"));
        }
        for (job, ..) in &jobs {
            let log = ran.log(job);
            let limit = if *job == "outputs" {
                "1048576 bytes"
            } else {
                "at most 16 MiB"
            };
            if ran.jobs[*job].status != "failed" || !log.contains(limit) || log.len() > 100_000 {
                wrong.push(format!(
                    "{runner}, {job}: {} {} bytes: {}",
                    ran.jobs[*job].status,
                    log.len(),
                    log.chars().take(300).collect::<String>()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Write to the row of job `id`, past every rule of the server.
async fn change(
    db: &rg_db::DatabaseConnection,
    id: i64,
    edit: impl FnOnce(&mut rg_db::entities::pipeline_job::ActiveModel),
) {
    use sea_orm::{ActiveModelTrait, IntoActiveModel};
    let job = rg_db::ops::pipeline_ops::get_job(db, id).await.unwrap();
    let mut row = job.unwrap().into_active_model();
    edit(&mut row);
    row.update(db).await.unwrap();
}

/// The log of a job that has ended, once it says anything: a line may still be on
/// its way to the database.
async fn log_of(db: &rg_db::DatabaseConnection, id: i64) -> String {
    for _ in 0..100 {
        let log = rg_db::ops::pipeline_ops::get_job_log_slice(db, id, 0, 10_000)
            .await
            .unwrap()
            .and_then(|slice| slice.content)
            .unwrap_or_default();
        if !log.is_empty() {
            return log;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    String::new()
}

/// card_1e91f4c5275c: a runner from before the limit puts in whatever the server
/// hands it, so a job that reads too much of the jobs it needs does not go to
/// one: it fails, and its log says why. A newer runner says it itself.
#[tokio::test]
async fn an_older_runner_is_not_handed_a_job_that_reads_too_much_of_others() {
    use sea_orm::Set;
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "reads-too-much").await;
    let first = job(&db, seeded.stage_id, "first", &["Make"]).await;
    change(&db, first, |row| {
        row.status = Set("success".into());
        row.outputs = Set(Some(
            serde_json::json!({ "big": "x".repeat(1_000_000) }).to_string(),
        ));
    })
    .await;
    let reads = |count: usize| {
        serde_json::json!([{
            "name": "Use",
            "run": format!(": {}", "${{ needs.first.outputs.big }}".repeat(count)),
        }])
    };
    for (name, count, protocol, handed) in [
        ("within", 3, "9", true),
        ("past-on-a-new-one", 20, "10", true),
        // The last: it ends the run.
        ("past", 20, "9", false),
    ] {
        let id = job(&db, seeded.stage_id, name, &["Use"]).await;
        change(&db, id, |row| {
            row.steps = Set(Some(reads(count).to_string()));
            row.job_context = Set(Some(
                serde_json::json!({ "secrets": [], "needs": { "first": "first" } }).to_string(),
            ));
        })
        .await;
        // Nothing is left once the job is refused, which is done by then.
        let seconds = if handed { 30 } else { 5 };
        let polled = poll_for(&base, &seeded, Some(protocol), seconds).await;
        let status = polled.status();
        let stored = rg_db::ops::pipeline_ops::get_job(&db, id)
            .await
            .unwrap()
            .unwrap();
        if handed {
            assert_eq!(status, StatusCode::OK, "{name}");
            assert_eq!(stored.status, "assigned", "{name}");
        } else {
            assert_eq!(status, StatusCode::NO_CONTENT, "{name}");
            assert_eq!(stored.status, "failed", "{name}");
            let log = log_of(&db, id).await;
            assert!(log.contains("at most 16 MiB"), "{name}: {log}");
        }
        // Out of the way of the next one.
        change(&db, id, |row| row.status = Set("canceled".into())).await;
    }
}

/// card_93fe2ee7c26d: an external runner, an older one too, is handed a call
/// among the jobs a job needs as one job, with what it left. A call that left more
/// than a job may fails the job that needs it, on any runner.
#[tokio::test]
async fn an_external_runner_is_handed_what_a_call_left() {
    use sea_orm::Set;
    let (base, db) = spawn_test_app_with_db().await;
    let ship = |name: &str| serde_json::json!({ "output": { "job": "deploy/ship", "name": name } });
    // v0.4.6 speaks 7.
    for protocol in ["7", "9", "10"] {
        // A run of its own: the job that is refused ends it.
        let seeded = seed(&base, &db, &format!("needs-a-call-{protocol}")).await;
        for (name, status, outputs) in [
            (
                "deploy/ship",
                "success",
                serde_json::json!({ "host": "a.b", "big": "x".repeat(600_000) }),
            ),
            ("deploy/check", "failed", serde_json::json!({})),
            ("deploy/never", "skipped", serde_json::json!({})),
        ] {
            let id = job(&db, seeded.stage_id, name, &["Make"]).await;
            change(&db, id, |row| {
                row.status = Set(status.into());
                row.outputs = Set(Some(outputs.to_string()));
            })
            .await;
        }
        for (name, value, handed) in [
            (
                "reads",
                vec![serde_json::json!({ "text": "https://" }), ship("host")],
                true,
            ),
            ("past", vec![ship("big"), ship("big")], false),
        ] {
            let id = job(
                &db,
                seeded.stage_id,
                &format!("{name}-{protocol}"),
                &["Use"],
            )
            .await;
            change(&db, id, |row| {
                row.job_context = Set(Some(
                    serde_json::json!({
                        "secrets": [],
                        "needs": { "deploy": "deploy" },
                        "needed_calls": { "deploy": { "url": value } },
                    })
                    .to_string(),
                ));
            })
            .await;
            // Nothing is left once the job is refused, which is done by then.
            let seconds = if handed { 30 } else { 5 };
            let polled = poll_for(&base, &seeded, Some(protocol), seconds).await;
            let status = polled.status();
            if handed {
                assert_eq!(status, StatusCode::OK, "{protocol}: {name}");
                let body = polled.json::<serde_json::Value>().await.unwrap();
                assert_eq!(
                    body["needs"],
                    serde_json::json!({
                        "deploy": { "result": "failure", "outputs": { "url": "https://a.b" } }
                    }),
                    "{protocol}"
                );
            } else {
                assert_eq!(status, StatusCode::NO_CONTENT, "{protocol}: {name}");
                let stored = rg_db::ops::pipeline_ops::get_job(&db, id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(stored.status, "failed", "{protocol}");
                let log = log_of(&db, id).await;
                assert!(log.contains("a call of a reusable workflow"), "{log}");
            }
            change(&db, id, |row| row.status = Set("canceled".into())).await;
        }
    }
}

/// card_1e91f4c5275c: every job of a run may leave 1 MiB, and all of them
/// together 50, as on GitHub: whatever needs them all is handed them all. The
/// job that passes it fails, and what it left is not kept.
#[tokio::test]
async fn what_the_jobs_of_a_run_leave_has_a_limit() {
    use sea_orm::Set;
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "run-outputs").await;
    // The limit is one of bytes: these are a quarter as many letters.
    let big = "😀".repeat(240_000);
    for n in 0..54 {
        let id = job(&db, seeded.stage_id, &format!("j{n}"), &["Make"]).await;
        change(&db, id, |row| {
            row.status = Set("success".into());
            row.outputs = Set(Some(serde_json::json!({ "big": big }).to_string()));
        })
        .await;
    }
    let last = job(&db, seeded.stage_id, "last", &["Make"]).await;
    assert_eq!(
        poll(&base, &seeded, Some("10")).await.status(),
        StatusCode::OK
    );
    let send = |path: &str, body: serde_json::Value| {
        reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{last}/{path}",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .json(&body)
            .send()
    };
    let started = send("start", serde_json::json!({})).await.unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let finished = send(
        "finish",
        serde_json::json!({ "status": "success", "exit_code": 0, "outputs": { "big": big } }),
    )
    .await
    .unwrap();
    assert_eq!(finished.status(), StatusCode::OK);
    let stored = rg_db::ops::pipeline_ops::get_job(&db, last)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
    assert_eq!(stored.outputs, None);
    let log = log_of(&db, last).await;
    assert!(log.contains("at most 50 MiB"), "{log}");
}

/// card_40b391e21442: `${{ env.NAME }}` in a step's `run:`, `env:` and
/// `working-directory` is what the steps before it made of the variable, as text,
/// however the script quotes it. One no step wrote reads as the workflow has it,
/// a piece of a command included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_reads_in_an_expression_what_a_step_wrote_on_both_runners() {
    const WORKFLOW: &str = r#"on:
  push:
  workflow_dispatch:
    inputs:
      note: { type: string }
jobs:
  read:
    runs-on: ubuntu-latest
    strategy: { matrix: { os: [linux] } }
    env:
      STAMP: before
      PLACE: nowhere
      SYSTEM: ${{ matrix.os }} on ${{ github.ref_name }}
      COVERED: ${{ matrix.os }}
      GIVEN: ${{ inputs.note }}
      SHOUT: ${{ inputs.note }}
      REF: on ${{ github.ref_name }}
      SAY: printf '%s\n' "untouched command"
      CALL: "true"
    steps:
      - run: |
          echo "at first [${{ env.STAMP }}] [${{ env.NEW }}]"
          mkdir -p nowhere kept
      - id: write
        run: |
          file=ENV; eval "file=\$GITHUB_$file"
          printf 'NEW=31\nSTAMP=after\nPLACE=kept\nlower=case\n' >> "$file"
          printf 'COVERED=written\nGIVEN=given\n' >> "$file"
          printf 'LOOKS=$%s\nCALL=echo "a  written" command\n' '{STAMP}' >> "$file"
          cat >> "$file" <<'TEXT'
          SHOUT=$(touch pwned); touch pwned 'one' "two" `touch pwned`
          REF=$(touch pwned) && touch pwned
          NAMELESS=$(touch pwned) || touch pwned
          TEXT
          printf 'EXPRESSION=$%s\n' '{{ steps.write.outputs.word }}' >> "$file"
          printf '%s\n' "MARKS=it's \"\$HOME\" \`id\` \\" >> "$file"
          echo word=output >> "$GITHUB_OUTPUT"
      - run: |
          echo bare ${{ env.NEW }} ${{ env.STAMP }} ${{ env.lower }} ${{ env.COVERED }} ${{ env.GIVEN }}
          echo "double [${{ env.NEW }}] [${{ env.STAMP }}] [${{ env.COVERED }}] [${{ env.GIVEN }}]"
          echo 'single [${{ env.NEW }}] [${{ env.STAMP }}] [${{ env.COVERED }}] [${{ env.GIVEN }}]'
          echo 'as text [${{ env.LOOKS }}] [${{ env.EXPRESSION }}] [${{ steps.write.outputs.word }}]'
          echo 'untouched [${{ env.SYSTEM }}] [${{ env.NOBODY }}]'
          cat <<'TEXT'
          document [${{ env.MARKS }}] [${{ env.LOOKS }}]
          TEXT
          cat <<'TEXT'
          with a variable [${{ env.MARKS }}] [${{ env.SYSTEM }}] $HOME
          TEXT
          cat <<'TEXT'
          with an output [${{ env.STAMP }}] [${{ env.SYSTEM }}] [${{ steps.write.outputs.word }}]
          TEXT
          cat <<TEXT
          open [${{ env.STAMP }}] [${{ env.SYSTEM }}]
          TEXT
          ${{ env.SAY }}
          ${{ env.CALL }} --flag
      - env:
          VALUE: ${{ env.NEW }} ${{ env.STAMP }} on ${{ env.SYSTEM }}
          TEXT: ${{ env.LOOKS }} ${{ env.EXPRESSION }} ${{ env.MARKS }}
          GIVING: ${{ env.GIVEN }} ${{ env.COVERED }}
        run: |
          echo "env [$VALUE] [$GIVING]"
          echo "env as text [$TEXT]"
          echo 'through its env [${{ env.VALUE }}]'
      - env: { STAMP: its own, NEW: "own ${{ env.NEW }}" }
        run: echo 'covered [${{ env.STAMP }}] [${{ env.NEW }}]'
      - env: { GIVEN: "own ${{ env.GIVEN }}", PREV: "${{ env.GIVEN }}" }
        run: |
          echo 'given covered [${{ env.GIVEN }}] [${{ env.PREV }}]'
      - env: { SHOUT: covered, THROUGH: "${{ env.SHOUT }}" }
        run: |
          echo shout ${{ env.PLACE }} ${{ env.REF }}
          echo "shout double [${{ env.THROUGH }}] [${{ env.REF }}]"
          echo 'shout single [${{ env.THROUGH }}] [${{ env.REF }}]'
          cat <<'TEXT'
          shout document [${{ env.THROUGH }}] [${{ env.REF }}]
          TEXT
      - run: |
          echo bare shout ${{ env.SHOUT }}
          echo nameless ${{ env.NAMELESS }} "[${{ env.NAMELESS }}]"
          test -e pwned || echo "nothing in a value ran"
      - working-directory: ${{ env.PLACE }}
        run: echo "in $(basename "$PWD")"
      - shell: python3 {0}
        run: print("python [${{ env.NEW }}] [${{ env.STAMP }}] [${{ env.GIVEN }}] [${{ env.SYSTEM }}]")
      - run: echo STAMP=again >> "$GITHUB_ENV"
      - run: echo 'the last one [${{ env.STAMP }}]'
"#;
    const MARKS: &str = r#"it's "$HOME" `id` \"#;
    const SHOUT: &str = r#"$(touch pwned); touch pwned 'one' "two" `touch pwned`"#;
    const REF: &str = "$(touch pwned) && touch pwned";
    let expected = [
        "at first [before] []".to_owned(),
        "bare 31 after case written given".to_owned(),
        "double [31] [after] [written] [given]".to_owned(),
        "single [31] [after] [written] [given]".to_owned(),
        "as text [${STAMP}] [${{ steps.write.outputs.word }}] [output]".to_owned(),
        "untouched [linux on main] []".to_owned(),
        format!("document [{MARKS}] [${{STAMP}}]"),
        format!("with a variable [{MARKS}] [linux on main] $HOME"),
        "with an output [after] [linux on main] [output]".to_owned(),
        "open [after] [linux on main]".to_owned(),
        "untouched command".to_owned(),
        r#""a written" command --flag"#.to_owned(),
        "env [31 after on linux on main] [given written]".to_owned(),
        format!("env as text [${{STAMP}} ${{{{ steps.write.outputs.word }}}} {MARKS}]"),
        "through its env [31 after on linux on main]".to_owned(),
        "covered [its own] [own 31]".to_owned(),
        "given covered [own given] [given]".to_owned(),
        format!("shout kept {REF}"),
        format!("shout double [{SHOUT}] [{REF}]"),
        format!("shout single [{SHOUT}] [{REF}]"),
        format!("shout document [{SHOUT}] [{REF}]"),
        format!("bare shout {SHOUT}"),
        "nameless $(touch pwned) || touch pwned [$(touch pwned) || touch pwned]".to_owned(),
        "nothing in a value ran".to_owned(),
        "in kept".to_owned(),
        "python [31] [after] [given] [linux on main]".to_owned(),
        "the last one [again]".to_owned(),
    ];
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        let log = ran.log("read [os=linux]");
        for line in &expected {
            if !log.lines().any(|printed| printed == line) {
                wrong.push(format!("{runner}: no `{line}`"));
            }
        }
        if ran.pipeline.status != "success" {
            wrong.push(format!("{runner}: {}\n{log}", ran.pipeline.status));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// W19CS-R3: what a job leaves for the next one is the text of its `outputs:`,
/// with nothing filled in but the expressions — in an output that reads a
/// variable, in one that does not, and in one that has both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reference_in_the_text_of_an_output_is_text_on_both_runners() {
    const WORKFLOW: &str = r#"on: push
jobs:
  probe:
    runs-on: ubuntu-latest
    strategy: { matrix: { db: [postgres] } }
    env: { OTHER: "ok ${{ matrix.db }}", SET: "${{ vars.PRICE }}" }
    outputs:
      reads: "${{ env.OTHER }}"
      through: "${{ env.SET }}"
      plain: "${{ vars.PRICE }}"
      literal: "$1 ${CI_REF_NAME}"
      mixed: "${{ env.OTHER }}|${{ vars.PRICE }}|${MATRIX_DB}"
    steps:
      - run: echo ran
  read:
    needs: probe
    runs-on: ubuntu-latest
    steps:
      - env:
          READS: ${{ needs.probe.outputs.reads }}
          THROUGH: ${{ needs.probe.outputs.through }}
          PLAIN: ${{ needs.probe.outputs.plain }}
          LITERAL: ${{ needs.probe.outputs.literal }}
          MIXED: ${{ needs.probe.outputs.mixed }}
        run: |
          echo "reads [$READS]"
          echo "through [$THROUGH]"
          echo "plain [$PLAIN]"
          echo "literal [$LITERAL]"
          echo "mixed [$MIXED]"
"#;
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        let log = ran.log("read");
        for line in [
            "reads [ok postgres]".to_owned(),
            format!("through [{LIKE_A_REFERENCE}]"),
            format!("plain [{LIKE_A_REFERENCE}]"),
            "literal [$1 ${CI_REF_NAME}]".to_owned(),
            format!("mixed [ok postgres|{LIKE_A_REFERENCE}|${{MATRIX_DB}}]"),
        ] {
            if !log.lines().any(|printed| printed == line) {
                wrong.push(format!("{runner}: no `{line}`\n{log}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_256e2892440a: `matrix.db` and `secrets.MATRIX_DB` are two values, also in
/// a job that names both, wherever one of its steps reads them; so are an input
/// and a secret of its name. A matrix a needed job makes is no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_value_is_read_beside_a_secret_of_its_name_on_both_runners() {
    const WORKFLOW: &str = r#"on:
  workflow_dispatch:
    inputs:
      note: { type: string }
jobs:
  list:
    runs-on: ubuntu-latest
    outputs: { dbs: "${{ steps.make.outputs.dbs }}" }
    steps:
      - id: make
        run: echo 'dbs=["made"]' >> "$GITHUB_OUTPUT"
  now:
    runs-on: ubuntu-latest
    strategy: { matrix: { db: [known], gone: [here] } }
    env: &env
      JOB: ${{ matrix.db }} ${{ inputs.note }}
    steps: &steps
      - env:
          DB: ${{ secrets.MATRIX_DB }}
          NONE: ${{ secrets.MATRIX_NONE }}
          NOTE: ${{ secrets.INPUT_NOTE }}
          EVENT: ${{ secrets.EVENT_INPUT_NOTE }}
          BOTH: ${{ matrix.db }}+${{ secrets.MATRIX_DB }}
          GONE: ${{ secrets.MATRIX_GONE }}
        run: |
          echo "a secret nobody set [$GONE] [${{ secrets.MATRIX_GONE }}] [${{ matrix.gone }}]"
          [ "$DB $NONE $NOTE $EVENT" = 's3cr3t-db s3cr3t-none s3cr3t-note s3cr3t-event' ] && echo the secrets
          [ "${{ secrets.MATRIX_DB }}" = s3cr3t-db ] && echo a secret in the script
          [ "$BOTH" = '${{ matrix.db }}+s3cr3t-db' ] && echo both in one
          echo 'named [${{ matrix.db }}] [${{ matrix.none }}] [${{ inputs.note }}] [${{ github.event.inputs.note }}]'
          mkdir -p '${{ matrix.db }}'
      - run: |
          echo 'unnamed [${{ matrix.db }}] [${{ matrix.none }}] [${{ inputs.note }}] [${{ github.event.inputs.note }}]'
          echo "job [$JOB] [${{ env.JOB }}]"
      - env:
          DB: ${{ matrix.db }}
          NONE: ${{ matrix.none }}
          NOTE: ${{ inputs.note }}
          EVENT: ${{ github.event.inputs.note }}
        run: echo "env [$DB] [$NONE] [$NOTE] [$EVENT]"
      - env:
          MATRIX_DB: own ${{ matrix.db }}
        run: |
          echo "covered [$MATRIX_DB] [${{ matrix.db }}]"
      - env:
          MATRIX_DB: own ${{ matrix.db }}
          KEY: ${{ secrets.MATRIX_DB }}
        run: |
          [ "${{ secrets.MATRIX_DB }}" = s3cr3t-db ] && echo 'both covered [${{ matrix.db }}]'
      - uses: ./.gitea/actions/say
        with: { db: "${{ matrix.db }}", key: "${{ secrets.MATRIX_DB }}" }
      - working-directory: ${{ matrix.db }}
        run: echo "in [$(basename "$PWD")]"
      - shell: python3 {0}
        run: print("python [${{ matrix.db }}] [${{ matrix.none }}]")
      - run: |
          echo OTHER=written >> "$GITHUB_ENV"
          mkdir -p kept && echo 1 > kept/one
      - env:
          AFTER: ${{ env.JOB }} ${{ env.OTHER }}
        run: |
          echo "after [$AFTER] [${{ env.JOB }}] [${{ matrix.db }}]"
          test -e pwned || echo nothing in a value ran
      - uses: actions/cache@v4
        with: { path: kept, key: "kept-${{ matrix.db }}-${{ matrix.none }}" }
  after:
    needs: list
    runs-on: ubuntu-latest
    strategy: { matrix: { db: "${{ fromJSON(needs.list.outputs.dbs) }}", gone: [here] } }
    env: *env
    steps: *steps
  call:
    uses: ./.gitea/workflows/called.yml
    with: { note: "${{ inputs.note }}" }
    secrets: inherit
  shapes:
    runs-on: ubuntu-latest
    strategy: { matrix: { db: ['', '  ', '${INPUT_NOTE} $(touch pwned)'] } }
    env: { JOB: "${{ matrix.db }}" }
    steps:
      - env:
          KEY: ${{ secrets.MATRIX_DB }}
          VALUE: ${{ matrix.db }}
          THROUGH: ${{ env.JOB }}
        run: |
          [ "$KEY" = s3cr3t-db ] && echo "shape [$VALUE] [$THROUGH] [$JOB]"
          echo 'shape in a script [${{ matrix.db }}] [${{ env.JOB }}]'
  late:
    runs-on: ubuntu-latest
    strategy: { matrix: { db: [known] } }
    steps:
      - env: { DB: "${{ secrets.MATRIX_DB }}" }
        run: |
          mkdir -p kept && echo 1 > kept/one
          echo OTHER=written >> "$GITHUB_ENV"
      - uses: actions/cache@v4
        env: { DB: "${{ matrix.db }}" }
        with: { path: kept, key: "late-${{ env.OTHER }}-${{ env.DB }}-${{ matrix.db }}" }
"#;
    const SAY: &str = r#"name: Say
inputs: { db: {}, key: {} }
runs:
  using: composite
  steps:
    - shell: bash
      env: { KEY: "${{ inputs.key }}" }
      run: |
        [ "$KEY" = s3cr3t-db ] && echo 'an action [${{ inputs.db }}]'
"#;
    // `INPUT_DB` holds an expression, `INPUT_NOTE` a text.
    const CALLED: &str = r#"on:
  workflow_call:
    inputs:
      note: { type: string }
      db: { type: string, default: "on ${{ github.ref_name }}" }
jobs:
  inner:
    runs-on: ubuntu-latest
    env: { JOB: "${{ inputs.db }}" }
    steps:
      - env:
          NOTE: ${{ secrets.INPUT_NOTE }}
          DB: ${{ secrets.INPUT_DB }}
          VALUE: ${{ inputs.db }}
        run: |
          [ "$NOTE" = s3cr3t-note ] && echo "called [$DB] [$VALUE] [$JOB]"
          echo 'called with [${{ inputs.note }}] [${{ inputs.db }}] [${{ env.JOB }}]'
"#;
    const NOTE: &str = r#"a "note" $(touch pwned) ${MATRIX_DB}"#;
    let files = [
        ("/ran/ci/contents/.gitea/actions/say/action.yml", SAY),
        ("/ran/ci/contents/.gitea/workflows/called.yml", CALLED),
    ];
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let started = Started::Dispatch(&[("note", NOTE)]);
        let ran = run_beside_files(runner, &files, WORKFLOW, started).await;
        let called = ran.log("call/inner");
        for line in [
            "called [] [on main] [on main]".to_owned(),
            format!("called with [{NOTE}] [on main] [on main]"),
        ] {
            if !called.lines().any(|printed| printed == line) {
                wrong.push(format!("{runner}: no `{line}`\n{called}"));
            }
        }
        for db in ["", "  ", "${INPUT_NOTE} $(touch pwned)"] {
            let log = ran.log(&format!("shapes [db={db}]"));
            for line in [
                format!("shape [{db}] [{db}] [{db}]"),
                format!("shape in a script [{db}] [{db}]"),
            ] {
                if !log.lines().any(|printed| printed == line) {
                    wrong.push(format!("{runner}: no `{line}`\n{log}"));
                }
            }
        }
        for (job, db) in [("now", "known"), ("after", "made")] {
            let log = ran.log(&format!("{job} [db={db}, gone=here]"));
            for line in [
                "the secrets".to_owned(),
                "a secret in the script".to_owned(),
                "both in one".to_owned(),
                "a secret nobody set [] [] [here]".to_owned(),
                format!("both covered [{db}]"),
                format!("an action [{db}]"),
                format!("named [{db}] [] [{NOTE}] [{NOTE}]"),
                format!("unnamed [{db}] [] [{NOTE}] [{NOTE}]"),
                format!("job [{db} {NOTE}] [{db} {NOTE}]"),
                format!("env [{db}] [] [{NOTE}] [{NOTE}]"),
                format!("covered [own {db}] [{db}]"),
                format!("in [{db}]"),
                format!("python [{db}] []"),
                format!("after [{db} {NOTE} written] [{db} {NOTE}] [{db}]"),
                "nothing in a value ran".to_owned(),
            ] {
                if !log.lines().any(|printed| printed == line) {
                    wrong.push(format!("{runner}: {job}: no `{line}`"));
                }
            }
            if !ran.cached(&format!("kept-{db}-")).await {
                wrong.push(format!("{runner}: {job}: no cache\n{log}"));
            }
        }
        if !ran.cached("late-written-known-known").await {
            let log = ran.log("late [db=known]");
            wrong.push(format!("{runner}: late: no cache\n{log}"));
        }
        if ran.pipeline.status != "success" {
            wrong.push(format!("{runner}: {}", ran.pipeline.status));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// No variable is read in a program that is no shell, nor in a document that
/// stays quoted: what a step wrote and could be code there is not written in,
/// and the step says so.
#[tokio::test]
async fn a_written_value_is_no_code_where_no_variable_is_read_on_both_runners() {
    const WORKFLOW: &str = r#"on:
  push:
  workflow_dispatch:
    inputs:
      note: { type: string }
jobs:
  read:
    runs-on: ubuntu-latest
    env: { GIVEN: "${{ inputs.note }}" }
    steps:
      - id: write
        run: |
          echo word=output >> "$GITHUB_OUTPUT"
          cat >> "$GITHUB_ENV" <<'TEXT'
          GIVEN="); print("ran as " + "code
          PLAIN=v1.2-rc
          LINES<<END
          a line
          DOC
          echo ran as code
          END
          TEXT
      - name: left out
        if: env.GIVEN == ''
        shell: python3 {0}
        run: print("${{ env.GIVEN }}")
      - name: a program
        continue-on-error: true
        shell: python3 {0}
        run: print("${{ env.GIVEN }}")
      - name: a program in a document
        continue-on-error: true
        run: |
          python3 - <<'DOC'
          print("${{ env.GIVEN }}", "${{ steps.write.outputs.word }}")
          DOC
      - name: a delimiter that is no word
        continue-on-error: true
        run: |
          python3 - <<'DOC!'
          print("${{ env.GIVEN }}")
          DOC!
      - name: in backticks
        continue-on-error: true
        run: |
          echo `python3 - <<'DOC'
          print("${{ env.GIVEN }}")
          DOC
          `
      - name: a plain value
        run: |
          python3 - <<'DOC'
          print("${{ env.PLAIN }}", "${{ steps.write.outputs.word }}")
          DOC
      - name: a document
        continue-on-error: true
        run: |
          cat <<'DOC'
          ${{ env.LINES }} ${{ steps.write.outputs.word }}
          DOC
      - run: echo 'and then [${{ env.GIVEN }}]'
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        let log = ran.log("read");
        assert!(!log.contains("ran as code"), "{runner}: {log}");
        for (name, times) in [("GIVEN", 4), ("LINES", 1)] {
            let refused = format!("`${{{{ env.{name} }}}}` is not written into this script");
            assert_eq!(log.matches(&refused).count(), times, "{runner}: {log}");
        }
        assert!(log.contains("v1.2-rc output"), "{runner}: {log}");
        assert!(
            log.contains(r#"and then ["); print("ran as " + "code]"#),
            "{runner}: {log}"
        );
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
    }
}

/// A runner that does not read `env.*` between the steps refuses a step with a
/// field it does not know: it is handed the script as the workflow has it, and
/// nothing else.
#[tokio::test]
async fn an_old_runner_is_handed_a_script_with_the_declared_variables() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "reads-env").await;
    let steps = serde_json::json!([{
        "name": "Read",
        "run": "echo before",
        "env": { "VALUE": "before" },
        "reads_env": {
            "run": [
                { "text": "echo " },
                { "env": { "name": "STAMP", "declared": [{ "text": "before" }] } },
            ],
        },
    }]);
    let mut without = steps.clone();
    without[0].as_object_mut().unwrap().remove("reads_env");
    // Both of one stage, so that the end of the first does not end the pipeline.
    let mut jobs = Vec::new();
    for name in ["first", "second"] {
        let job_id = job(&db, seeded.stage_id, name, &[]).await;
        let names = ["Read".to_owned()];
        rg_db::ops::pipeline_step_ops::create_job_steps(&db, job_id, &steps.to_string(), &names)
            .await
            .unwrap();
        jobs.push(job_id);
    }
    for (job_id, protocol, expected) in [(jobs[0], "9", without), (jobs[1], "10", steps)] {
        let handed = poll(&base, &seeded, Some(protocol)).await;
        assert_eq!(handed.status(), StatusCode::OK, "protocol {protocol}");
        let handed = handed.json::<serde_json::Value>().await.unwrap();
        assert_eq!(handed["job_id"], job_id);
        assert_eq!(handed["steps"], expected, "protocol {protocol}");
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

/// card_f06ad17a8169: the `if:` of a step reads the matrix, of one written down and
/// of one a needed job leaves. A value is a value there, whatever quotes it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_if_of_a_step_reads_the_matrix_on_both_runners() {
    // The condition, whether it holds for `linux`, and for the other value.
    let cases = [
        ("matrix.os == 'linux'", true, false),
        ("matrix.os != 'linux'", false, true),
        ("${{ matrix.os == 'linux' }}", true, false),
        ("matrix['OS'] == 'linux'", true, false),
        ("matrix.os == 'x'' || ''y'", false, true),
        ("contains(matrix.os, 'nux') && success()", true, false),
        ("failure() && matrix.os == 'linux'", false, false),
        ("matrix.on != \"it's\" && matrix.os == 'linux'", true, false),
        ("'matrix.os' == 'linux'", false, false),
        ("matrix.on", true, true),
        ("matrix.on == true", true, true),
        ("matrix.on == 'true'", false, false),
        ("matrix.count > 9", true, true),
        ("matrix.count == '18'", true, true),
        ("matrix.missing", false, false),
        ("matrix.missing == ''", true, true),
        ("github.ref_name == 'main' && matrix.on", true, true),
    ];
    let steps = a_step_for_each_condition(&cases.map(|(condition, holds, _)| (condition, holds)));
    let workflow = format!(
        r#"on: push
jobs:
  list:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{{{ steps.s.outputs.matrix }}}}
    steps:
      - id: s
        run: |
          cat >> "$GITHUB_OUTPUT" <<'TEXT'
          matrix={{"os":["linux","x' || 'y"],"on":[true],"count":[18]}}
          TEXT
  fixed:
    runs-on: ubuntu-latest
    strategy: {{ matrix: {{ os: [linux, "x' || 'y"], on: [true], count: [18] }} }}
    steps:
{steps}  late:
    runs-on: ubuntu-latest
    needs: list
    strategy: {{ matrix: "${{{{ fromJSON(needs.list.outputs.matrix) }}}}" }}
    steps:
{steps}"#
    );
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        for job in ["fixed", "late"] {
            let variants = ran.jobs.keys().filter(|name| name.starts_with(job));
            let variants = variants.collect::<Vec<_>>();
            assert_eq!(variants.len(), 2, "{runner}, {job}: {:?}", ran.jobs.keys());
            for variant in variants {
                let expected = cases.map(|(condition, linux, other)| {
                    (
                        condition,
                        if variant.contains("linux") {
                            linux
                        } else {
                            other
                        },
                    )
                });
                let found = wrong_in(&ran, variant, &[], &expected).await;
                wrong.extend(
                    found
                        .into_iter()
                        .map(|found| format!("{runner}, {variant}: {found}")),
                );
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// card_14a03ae43d35: an expression in a script is its own value, and not what the
/// step's `env:` calls by the name it is read from. A script whose here-document
/// has a delimiter that a step wrote has the values too, or does not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_reads_an_expression_the_steps_env_covers_on_both_runners() {
    const WORKFLOW: &str = r#"on:
  workflow_dispatch:
    inputs:
      note: { type: string }
      body: { type: string }
jobs:
  read:
    runs-on: ubuntu-latest
    strategy: { matrix: { os: [linux], odd: ["it's"] } }
    env: { DELIM: TEXT, STAMP: declared, RUN: ": #" }
    steps:
      - id: write
        run: |
          echo 'DELIM=TEXT+' >> "$GITHUB_ENV"
          echo STAMP=written >> "$GITHUB_ENV"
          echo RUN=env >> "$GITHUB_ENV"
      - env:
          INPUT_NOTE: own ${{ inputs.note }}
          MATRIX_OS: covered
        run: |
          echo "double [${{ inputs.note }}] [${{ matrix.os }}]"
          echo 'single [${{ inputs.note }}] [${{ matrix.os }}]'
          echo 'through [${{ env.INPUT_NOTE }}] [${{ env.MATRIX_OS }}]'
          echo "variable [$INPUT_NOTE] [$MATRIX_OS]"
          cat <<'TEXT'
          document [${{ inputs.note }}] [${{ matrix.os }}]
          TEXT
      - env: { INPUT_NOTE: own }
        run: echo 'beside [${{ inputs.note }}] [${{ env.STAMP }}]'
      - run: |
          cat <<'${{ env.DELIM }}'
          plain [${{ matrix.os }}]
          ${{ env.DELIM }}
      - run: |
          ${{ env.RUN }} cat <<'TEXT!'
          a document by now [${{ matrix.os }}]
          TEXT!
      - name: an odd value
        continue-on-error: true
        run: |
          cat <<'${{ env.DELIM }}'
          odd [${{ matrix.odd }}]
          ${{ env.DELIM }}
      - name: an odd value in a document by now
        continue-on-error: true
        run: |
          ${{ env.RUN }} cat <<'TEXT!'
          odd [${{ matrix.odd }}]
          TEXT!
      - name: a value that ends its document
        continue-on-error: true
        run: |
          ${{ env.RUN }} cat <<'TEXT+'
          ${{ inputs.body }}
          echo beyond the document
          TEXT+
"#;
    const NOTE: &str = r#"it's ${STAMP} "here""#;
    let expected = [
        format!("double [{NOTE}] [linux]"),
        format!("single [{NOTE}] [linux]"),
        format!("through [own {NOTE}] [covered]"),
        format!("variable [own {NOTE}] [covered]"),
        format!("document [{NOTE}] [linux]"),
        format!("beside [{NOTE}] [written]"),
        "plain [linux]".to_owned(),
        "a document by now [linux]".to_owned(),
    ];
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let inputs = [("note", NOTE), ("body", "TEXT+")];
        let ran = run_started_by(runner, WORKFLOW, Started::Dispatch(&inputs)).await;
        let (_, job) = ran.jobs.first_key_value().unwrap();
        let log = job.log.clone().unwrap_or_default();
        if log.contains("beyond the document")
            || !log.contains("`${{ inputs.body }}` is not written into this script")
        {
            wrong.push(format!("{runner}: a value ended its document"));
        }
        for line in &expected {
            if !log.lines().any(|printed| printed == line) {
                wrong.push(format!("{runner}: no `{line}`"));
            }
        }
        if log.lines().any(|line| line.starts_with("odd [$"))
            || log
                .matches("`${{ matrix.odd }}` is not written into this script")
                .count()
                != 2
        {
            wrong.push(format!("{runner}: an expression was left in a script"));
        }
        if ran.pipeline.status != "success" || !wrong.is_empty() {
            wrong.push(format!("{runner}: {}\n{log}", ran.pipeline.status));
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
      - id: broken
        continue-on-error: true
        run: |
          echo word=broken >> "$GITHUB_OUTPUT"
          echo "failed in the summary" >> "$GITHUB_STEP_SUMMARY"
          exit 1
      - run: echo "left ${{ steps.broken.outputs.word }}"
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
            "failed in the summary",
            "left broken",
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

/// card_b9abee3bf0a9: `path:` of `actions/cache` takes patterns and `~`, as GitHub
/// reads them. Such a line was looked for as it is spelled: the cache was stored
/// with nothing in it, and the next run was told `cache-hit: true`, left its
/// installation out and went on without the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cache_kept_by_a_pattern_or_under_home_comes_back_on_both_runners() {
    // `path:`, the file the first job makes, whether the second one has it.
    let cases = [
        ("kept", "kept/file", true),
        ("~/.kept", "$HOME/.kept/file", true),
        (
            "~/.kept/reg*/ind?x/**",
            "$HOME/.kept/registry/index/a/file",
            true,
        ),
        ("deep/**/kept", "deep/a/b/kept/file", true),
        ("[k-l]ept-*.txt", "kept-1.txt", true),
        ("elsewhere", "other/file", false),
        ("*.none", "another/file", false),
    ];
    let mut workflow = String::from("on: push\njobs:\n");
    // The jobs of the server's own runner have one workspace. Nothing is left in it
    // for the second ones to find but what a cache brings back.
    let saves: Vec<String> = (0..cases.len()).map(|n| format!("save-{n}")).collect();
    workflow.push_str(&format!(
        r#"  clear:
    runs-on: ubuntu-latest
    needs: [{}]
    steps:
      - run: rm -rf kept "$HOME/.kept" deep kept-1.txt other another
"#,
        saves.join(", ")
    ));
    for (n, (path, file, _)) in cases.iter().enumerate() {
        for (job, needs) in [("save", ""), ("use", "clear")] {
            workflow.push_str(&format!(
                r#"  {job}-{n}:
    runs-on: ubuntu-latest
    needs: [{needs}]
    steps:
      - id: kept
        uses: actions/cache@v4
        with: {{ path: "{path}", key: "case-{n}" }}
      - run: |
          test -s "{file}" && there=yes || there=no
          echo "hit [${{{{ steps.kept.outputs.cache-hit }}}}] there [$there]"
      - if: steps.kept.outputs.cache-hit != 'true'
        run: mkdir -p "$(dirname "{file}")" && echo installed > "{file}"
"#
            ));
        }
    }
    let mut wrong = Vec::new();
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        for (n, (path, _, kept)) in cases.iter().enumerate() {
            let (saved, used) = (ran.log(&format!("save-{n}")), ran.log(&format!("use-{n}")));
            let expected = if *kept {
                "hit [true] there [yes]"
            } else {
                "hit [] there [no]"
            };
            let nothing = "CI cache 'case-";
            if !used.lines().any(|line| line == expected)
                || ran.cached(&format!("case-{n}")).await != *kept
                || saved.contains(nothing) == *kept
            {
                wrong.push(format!("{runner}, `{path}`:\n{saved}\n--\n{used}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n====\n"));
}

/// card_b9abee3bf0a9: `path:` of `actions/upload-artifact` takes them as well, a list
/// of them too. A `!` line leaves out what a line above it took.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_artifact_named_by_a_pattern_or_under_home_has_its_files_on_both_runners() {
    let workflow = r#"on: push
jobs:
  pack:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p out/deep "$HOME/.report"
          echo a > out/a.txt; echo b > out/deep/b.txt
          echo c > out/c.log; echo d > out/draft.txt
          echo e > "$HOME/.report/e.xml"
      - uses: actions/upload-artifact@v4
        with:
          name: kept
          include-hidden-files: true
          path: |
            out/**/*.txt
            ~/.report/*.xml
            !out/draft.txt
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        let log = ran.log("pack");
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
        let artifacts = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id).await;
        let artifact = artifacts
            .unwrap()
            .pop()
            .unwrap_or_else(|| panic!("{runner}: {log}"));
        let answered = reqwest::Client::new()
            .get(format!(
                "{}/api/v1/artifacts/{}/download",
                ran.base, artifact.id
            ))
            .bearer_auth(&ran.token)
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), StatusCode::OK, "{runner}");
        let bytes = answered.bytes().await.unwrap();
        let mut archive = tar::Archive::new(std::io::Cursor::new(bytes));
        let files = archive.entries().unwrap().map(Result::unwrap);
        let files = files.filter(|entry| entry.header().entry_type().is_file());
        let files = files.map(|entry| entry.path().unwrap().display().to_string());
        let files: std::collections::BTreeSet<_> = files.collect();
        let expected = [".report/e.xml", "out/a.txt", "out/deep/b.txt"].map(str::to_owned);
        assert_eq!(files, expected.into(), "{runner}: {log}");
    }
}

/// card_b1c80afd7fa6: the `with:` of a call reads `vars.*` and `github.*`, and a
/// matrix `fromJSON()` of an input and of a variable. Where one has no value in a
/// run, the one job or call that needs it fails and says why; the file was refused
/// whole for either, whatever the value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_and_a_matrix_read_the_variables_and_the_event_on_both_runners() {
    const CALLED: &str = r#"
on:
  workflow_call:
    inputs:
      region: { type: string }
      ref: { type: string }
      pushed: { type: boolean }
      count: { type: number }
      price: { type: string }
      list: { type: string, default: '["one"]' }
jobs:
  show:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        item: ${{ fromJSON(inputs.list) }}
    steps:
      - run: echo "[${{ inputs.region }}|${{ inputs.ref }}|${{ inputs.pushed }}|${{ inputs.count }}|${{ matrix.item }}]"
      - run: echo '<${{ inputs.price }}>'
      - if: inputs.pushed && inputs.count == 3
        run: echo typed
"#;
    const WORKFLOW: &str = r#"
on:
  push:
  workflow_dispatch:
    inputs:
      sizes: { type: string }
jobs:
  call:
    uses: ./.gitea/workflows/called.yml
    with:
      region: ${{ vars.REGION }}
      ref: on-${{ github.ref_name }}
      pushed: ${{ github.event_name == 'push' }}
      count: ${{ fromJSON(vars.COUNT) }}
      price: ${{ vars.PRICE }}
      list: ${{ vars.TARGETS }}
  unset:
    uses: ./.gitea/workflows/called.yml
    with:
      count: ${{ vars.NOBODY_SET_IT }}
  text:
    uses: ./.gitea/workflows/called.yml
    with:
      count: ${{ vars.COUNT }}
  targets:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        target: ${{ fromJSON(vars.TARGETS) }}
        include: ${{ fromJSON(vars.NOBODY_SET_IT || '[]') }}
    steps:
      - run: echo "to ${{ matrix.target }}"
  sizes:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        size: ${{ fromJSON(inputs.sizes) }}
    steps:
      - if: matrix.size == 2 && matrix.size != '02x'
        run: echo "size ${{ matrix.size }}"
  asked:
    if: matrix.size == 1
    runs-on: ubuntu-latest
    strategy:
      matrix: ${{ fromJSON(github.event.inputs.sizes) }}
    steps:
      - run: echo never
  by-hand:
    if: github.event_name == 'workflow_dispatch'
    runs-on: ubuntu-latest
    strategy:
      matrix:
        size: ${{ fromJSON(inputs.sizes) }}
    steps:
      - run: echo "by hand"
"#;
    let files = [("/ran/ci/contents/.gitea/workflows/called.yml", CALLED)];
    for runner in RUNNERS {
        let ran = run_beside_files(runner, &files, WORKFLOW, Started::Push).await;
        let status = |job: &str| {
            let _ = ran.log(job);
            ran.jobs[job].status.clone()
        };
        for target in ["eu", "us"] {
            let log = ran.log(&format!("call/show [item={target}]"));
            assert!(
                log.contains(&format!("[eu-west|on-main|true|3|{target}]")),
                "{runner}: {log}"
            );
            assert!(
                log.contains(&format!("<{LIKE_A_REFERENCE}>")),
                "{runner}: {log}"
            );
            assert!(log.contains("typed"), "{runner}: {log}");
            let log = ran.log(&format!("targets [target={target}]"));
            assert!(log.contains(&format!("to {target}")), "{runner}: {log}");
        }
        for (job, reason) in [
            (
                "unset/show [item=one]",
                "`unset` cannot call called.yml: its input `count` is a `number`, and \
                 `vars.NOBODY_SET_IT` is empty in this run",
            ),
            (
                "text/show [item=one]",
                "its input `count` is a `number`, and `vars.COUNT` is a text",
            ),
            (
                "sizes",
                "The matrix could not be expanded: job 'ci/sizes' `fromJSON(inputs.sizes)`: \
                 fromJSON() was given an empty text",
            ),
            (
                "asked",
                "`fromJSON(github.event.inputs.sizes)`: fromJSON() was given an empty text",
            ),
        ] {
            assert_eq!(status(job), "failed", "{runner}: {job}");
            assert!(ran.log(job).contains(reason), "{runner}: {}", ran.log(job));
        }
        assert_eq!(status("by-hand"), "skipped", "{runner}");

        let started = Started::Dispatch(&[("sizes", "[1, 2]")]);
        let ran = run_beside_files(runner, &files, WORKFLOW, started).await;
        for (job, says) in [("sizes [size=1]", false), ("sizes [size=2]", true)] {
            let log = ran.log(job);
            assert_eq!(log.contains("size 2"), says, "{runner}: {job}: {log}");
            assert_eq!(ran.jobs[job].status, "success", "{runner}: {job}: {log}");
        }
        assert!(ran.log("by-hand [size=1]").contains("by hand"), "{runner}");
        let log = ran.log("asked");
        assert!(
            log.contains("must be a JSON object of matrix dimensions"),
            "{runner}: {log}"
        );
    }
}

/// W20CI-R4: a matrix the run gives nothing for costs its own job, whatever that job
/// would make of it; the others run. So does an input beside another text in the path
/// of an artifact. Each refused the whole pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_matrix_nobody_could_make_costs_one_job_on_both_runners() {
    const WORKFLOW: &str = r#"
on:
  push:
  workflow_dispatch:
    inputs:
      dirs: { type: string }
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: echo linted
  published:
    runs-on: ubuntu-latest
    strategy: { matrix: { dir: "${{ fromJSON(inputs.dirs) }}" } }
    steps:
      - run: echo never
      - uses: actions/upload-artifact@v4
        with: { name: "pkg-${{ matrix.dir }}", path: "${{ matrix.dir }}/out" }
  decided:
    runs-on: ubuntu-latest
    strategy: { matrix: { dir: "${{ fromJSON(inputs.dirs) }}" } }
    steps:
      - run: echo never
      - if: fromJSON(matrix.dir) != 1
        uses: actions/upload-artifact@v4
        with: { name: out, path: out }
  fields:
    runs-on: "${{ matrix.dir }}"
    name: Build in ${{ matrix.dir }}
    environment: at-${{ matrix.dir }}
    continue-on-error: is-${{ matrix.dir }}
    container: image:${{ matrix.dir }}
    strategy: { matrix: { dir: "${{ fromJSON(inputs.dirs) }}" } }
    steps:
      - run: echo never
      - uses: actions/cache@v4
        with: { key: "k-${{ matrix.dir }}", path: "${{ matrix.dir }}/out" }
      - uses: actions/upload-artifact@v4
        with: { name: ".${{ matrix.dir }}", path: out }
  part-of-a-path:
    runs-on: ubuntu-latest
    steps:
      - run: echo never
      - uses: actions/upload-artifact@v4
        with: { name: out, path: "${{ inputs.dirs }}/out" }
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, WORKFLOW).await;
        assert_eq!(ran.jobs["lint"].status, "success", "{runner}");
        for (job, reason) in [
            ("published", "The matrix could not be expanded"),
            ("decided", "The matrix could not be expanded"),
            ("fields", "The matrix could not be expanded"),
            (
                "part-of-a-path",
                "actions/upload-artifact: artifact path must stay within the workspace: /out. \
                 No value in this run: `inputs.dirs`.",
            ),
        ] {
            let log = ran.log(job);
            assert_eq!(ran.jobs[job].status, "failed", "{runner}: {job}: {log}");
            assert!(log.contains(reason), "{runner}: {job}: {log}");
        }
        assert_eq!(ran.jobs.len(), 5, "{runner}");
    }
}

/// card_e567ae382219: a `concurrency.group` that comes out empty is refused by the
/// expression it was written as. It was the group `` of every such pipeline of the
/// repository, and they cancelled one another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_concurrency_group_is_refused_by_its_expression() {
    const WORKFLOW: &str = r#"
on:
  push:
  workflow_dispatch:
    inputs:
      target: { type: string }
concurrency:
  group: ${{ inputs.target }}
  cancel-in-progress: true
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - run: echo "deployed ${{ inputs.target }}"
"#;
    let ran = run_on("embedded", WORKFLOW).await;
    let logs = ran.jobs.values().filter_map(|job| job.log.as_deref());
    let logs = logs.collect::<String>();
    assert_eq!(ran.pipeline.status, "failed", "{logs}");
    assert!(
        logs.contains("ci.yml: concurrency.group `${{ inputs.target }}` is empty in this run"),
        "{logs}"
    );
    assert!(!ran.jobs.contains_key("deploy"), "{logs}");

    let started = Started::Dispatch(&[("target", "staging")]);
    let ran = run_started_by("embedded", WORKFLOW, started).await;
    assert!(ran.log("deploy").contains("deployed staging"));
    assert_eq!(
        ran.pipeline.concurrency_group.as_deref(),
        Some("staging"),
        "a group with a value is kept"
    );
}

/// card_beeb1aba6c7d: a `number` nobody typed into the form is empty, and it was 0;
/// a `number` and a `boolean` of a call are of their type in a matrix, and they
/// were texts, which no `exclude` matched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blank_number_is_empty_and_a_number_in_a_matrix_is_one_on_both_runners() {
    const CALLED: &str = r#"
on:
  workflow_call:
    inputs:
      count: { type: number }
      flag: { type: boolean }
jobs:
  show:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        count: ["${{ inputs.count }}", 7]
        flag: ["${{ inputs.flag }}"]
        exclude:
          - count: 7
            flag: true
    steps:
      - if: matrix.count == '3.0' && matrix.flag == true
        run: echo "a number and a boolean"
"#;
    const WORKFLOW: &str = r#"
on:
  workflow_dispatch:
    inputs:
      blank: { type: number }
      sent: { type: number }
      given: { type: number, default: 5 }
      cleared: { type: number, default: 5 }
jobs:
  read:
    runs-on: ubuntu-latest
    steps:
      - run: echo "[${{ inputs.blank }}|${{ github.event.inputs.blank }}|${{ inputs.sent }}|${{ inputs.given }}|${{ inputs.cleared }}]"
      - if: inputs.blank
        run: echo count""ed
      - if: inputs.given == 5
        run: echo five
  call:
    uses: ./.gitea/workflows/called.yml
    with: { count: 3, flag: true }
  hand-on:
    uses: ./.gitea/workflows/called.yml
    with:
      count: ${{ inputs.blank }}
  hand-default-on:
    uses: ./.gitea/workflows/called.yml
    with:
      count: ${{ fromJSON(inputs.cleared) }}
"#;
    let files = [("/ran/ci/contents/.gitea/workflows/called.yml", CALLED)];
    for runner in RUNNERS {
        // W20CI-R1: a field left blank has the default of its input, as on GitHub.
        let started = Started::Dispatch(&[("sent", ""), ("cleared", "")]);
        let ran = run_beside_files(runner, &files, WORKFLOW, started).await;
        let log = ran.log("read");
        assert!(log.contains("[|||5|5]"), "{runner}: {log}");
        assert!(!log.contains("counted"), "{runner}: {log}");
        assert!(log.contains("five"), "{runner}: {log}");
        let log = ran.log("call/show [count=3, flag=true]");
        assert!(log.contains("a number and a boolean"), "{runner}: {log}");
        let shown = ran.jobs.keys().filter(|name| name.starts_with("call/"));
        assert_eq!(shown.count(), 1, "{runner}: the 7 is excluded");
        let _ = ran.log("hand-default-on/show [count=5, flag=false]");
        let refused = ran.jobs.keys().find(|name| name.starts_with("hand-on/"));
        let log = ran.log(refused.expect("the call is refused, not the file"));
        assert!(
            log.contains(
                "its input `count` is a `number`, and `inputs.blank` is empty in this run"
            ),
            "{runner}: {log}"
        );
    }
}

/// card_63cbfa3bbac9: `inputs.*`, `matrix.*` and `secrets.*` are what they were when
/// the job started, whatever a step wrote under the names of their variables; the
/// variables themselves, and `env.*`, are what it wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expression_is_not_what_a_step_wrote_under_its_variable_on_both_runners() {
    const WORKFLOW: &str = r#"
on:
  workflow_dispatch:
    inputs:
      note: { type: string }
jobs:
  read:
    runs-on: ubuntu-latest
    strategy: { matrix: { os: [linux] } }
    env:
      PASSED: job ${{ inputs.note }}
    steps:
      - run: |
          mkdir -p linux
          for name in INPUT_NOTE MATRIX_OS MATRIX_DB; do
            echo "$name=written" >> "$GITHUB_ENV"
          done
      - env:
          SEEN: ${{ inputs.note }}|${{ matrix.os }}
        run: |
          echo "script [${{ inputs.note }}|${{ matrix.os }}]"
          echo 'quoted [${{ inputs.note }}]'
          echo "field [$SEEN] [$PASSED]"
          echo "variable [$INPUT_NOTE|$MATRIX_OS]"
          echo "env [${{ env.INPUT_NOTE }}]"
          test "${{ secrets.MATRIX_DB }}" != written && echo "the secret is kept"
      - env: { INPUT_NOTE: own }
        run: echo "covered [${{ inputs.note }}] [$INPUT_NOTE]"
      - working-directory: ${{ matrix.os }}
        run: echo "in [${PWD##*/}]"
      - run: echo "WROTE=wrote" >> "$GITHUB_ENV"
      - uses: actions/cache@v4
        with:
          path: ${{ matrix.os }}
          key: k-${{ matrix.os }}-${{ github.ref_name }}-${{ env.MATRIX_OS }}-$WROTE
"#;
    for runner in RUNNERS {
        let started = Started::Dispatch(&[("note", "asked $(id)")]);
        let ran = run_started_by(runner, WORKFLOW, started).await;
        let log = ran.log("read [os=linux]");
        for expected in [
            "script [asked $(id)|linux]",
            "quoted [asked $(id)]",
            "field [asked $(id)|linux] [job asked $(id)]",
            "variable [written|written]",
            "env [written]",
            "the secret is kept",
            "covered [asked $(id)] [own]",
            "in [linux]",
        ] {
            assert!(log.contains(expected), "{runner}: {expected} in {log}");
        }
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
        // W20CI-R2: and the key of a cache, as its path is.
        let key = "k-linux-main-written-wrote";
        assert!(ran.cached(key).await, "{runner}: {log}");
    }
}

/// card_1a3fbdea6541: the name of a context is the same in any case, in an `if:`, in
/// a text and in an action's file. A workflow that wrote `Matrix.os` was refused.
/// What stands in quotes, or beside an expression, is the author's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_context_is_found_in_any_case_on_both_runners() {
    const ACTION: &str = r#"name: greet
inputs:
  who: { default: nobody }
  os: { default: none }
runs:
  using: composite
  steps:
    - if: Inputs.who == 'plain'
      shell: bash
      run: echo "greeted ${{ INPUTS.who }} on ${{ Inputs.os }}"
"#;
    const WORKFLOW: &str = r#"
on:
  workflow_dispatch:
    inputs:
      note: { type: string }
concurrency:
  # The end of the first expression is not in its text; ${{ is not open here.
  group: ${{ GitHub['Ref_Name'] || '}}' }}-${{ Inputs.note == '}}' && 'no' || Inputs.note }}
jobs:
  first:
    if: GitHub.Event_Name == 'workflow_dispatch' && Inputs.note == 'asked'
    runs-on: ubuntu-latest
    outputs:
      word: ${{ Steps.say.Outputs.word }}
    steps:
      - id: say
        run: echo "word=said" >> "$GITHUB_OUTPUT"  # {{ Matrix.os }}
  second:
    needs: first
    if: Needs.first.Result == 'success'
    runs-on: ubuntu-latest
    strategy: { matrix: { os: [linux], region: ["${{ Vars.REGION }}"] } }
    env: { WORD: "${{ Needs.first['Outputs'].word }}", SHAPE: "{{ Matrix.os }}" }
    steps:
      - uses: actions/checkout@v4
      - if: Matrix.os == 'linux' && Vars.REGION == 'eu-west' && Env.WORD == 'said'
        run: echo "bare names"
      - if: ${{ MATRIX['os'] == 'linux' && 'Matrix.os' != 'x' }}
        run: echo "in braces"
      - env: { SEEN: "${{ Matrix.region }}|${{ Env.WORD }}" }
        run: echo "text [${{ Matrix.os }}|$SEEN|${{ GitHub.Event.Inputs.note }}] Matrix.os"
      - run: echo "index [${{ GitHub['Ref_Name'] }}|${{ Matrix['os'] }}] $SHAPE {{ GitHub.Ref }}"
      - if: ${{ Matrix.os != '}}' && Matrix.region == 'eu-west' }}
        run: echo "braces in quotes"
      - if: "'Matrix.os' == 'matrix.os'"
        run: echo "texts are compared without regard to case"
      - uses: ./greet
        with: { who: plain, os: "${{ Matrix.os }}" }
"#;
    let files = [("/ran/ci/contents/greet/action.yml", ACTION)];
    for runner in RUNNERS {
        let started = Started::Dispatch(&[("note", "asked")]);
        let ran = run_beside_files(runner, &files, WORKFLOW, started).await;
        assert_eq!(
            ran.pipeline.concurrency_group.as_deref(),
            Some("main-asked"),
            "{runner}"
        );
        let second = ran.jobs.keys().find(|name| name.starts_with("second"));
        let log = ran.log(second.expect("the workflow is read"));
        for expected in [
            "bare names",
            "in braces",
            "text [linux|eu-west|said|asked] Matrix.os",
            "index [main|linux] {{ Matrix.os }} {{ GitHub.Ref }}",
            "braces in quotes",
            "texts are compared without regard to case",
            "greeted plain on linux",
        ] {
            assert!(log.contains(expected), "{runner}: {expected} in {log}");
        }
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
    }
}

/// card_3f27f72f562b: a JavaScript action has its inputs and its state under the
/// names GitHub gives them, and a variable no program can be started with is named
/// in the log of the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_javascript_action_reads_any_name_and_a_long_variable_is_named_on_both_runners() {
    const ACTION: &str = r#"name: names
inputs:
  foo.bar: { default: one }
  2nd try: { default: again }
runs:
  using: node20
  main: main.js
  post: post.js
"#;
    // In the place of Node: says what it was started with, and saves a state. A
    // shell keeps what it cannot name out of what it starts itself.
    const WORKFLOW: &str = r#"
on: push
jobs:
  names:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: |
          mkdir "$RUNNER_TEMP/bin"
          cat > "$RUNNER_TEMP/bin/node" <<'END'
          #!/bin/sh
          tr '\0' '\n' < "/proc/$$/environ" | grep -E '^(INPUT|STATE)_' | sed "s/^/${1##*/}: /"
          echo 'cache.hit=yes' >> "$GITHUB_STATE"
          END
          chmod +x "$RUNNER_TEMP/bin/node"
          echo "$RUNNER_TEMP/bin" >> "$GITHUB_PATH"
      - uses: ./names
        with: { Foo.Bar: two }
  long:
    runs-on: ubuntu-latest
    steps:
      - run: echo "NOTES=$(head -c 200000 /dev/zero | tr '\0' x)" >> "$GITHUB_ENV"
      - run: echo never
"#;
    let files = [
        ("/ran/ci/contents/names/action.yml", ACTION),
        ("/ran/ci/contents/names/main.js", "// main"),
        ("/ran/ci/contents/names/post.js", "// post"),
    ];
    for runner in RUNNERS {
        let ran = run_beside_files(runner, &files, WORKFLOW, Started::Push).await;
        let log = ran.log("names");
        for expected in [
            "main.js: INPUT_FOO.BAR=two",
            "main.js: INPUT_2ND_TRY=again",
            "post.js: INPUT_FOO.BAR=two",
            "post.js: STATE_cache.hit=yes",
        ] {
            assert!(log.contains(expected), "{runner}: {expected} in {log}");
        }
        assert_eq!(ran.jobs["names"].status, "success", "{runner}: {log}");
        let log = ran.log("long");
        assert!(
            log.contains("the variable `NOTES` is 200000 bytes long"),
            "{runner}: {log}"
        );
        assert_eq!(ran.jobs["long"].status, "failed", "{runner}: {log}");
    }
}

/// card_1896cfed00da: a job's `environment.url` is read once its last step has ended,
/// however the job ended, and becomes a link on the page of the pipeline and in the
/// list of environments. What is no ordinary web address does not, and neither fails
/// the job nor goes unsaid.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_says_where_it_deployed_to() {
    let workflow = r#"
on: push
env:
  STAGE: before
jobs:
  deploy:
    runs-on: ubuntu-latest
    outputs:
      host: ${{ steps.ship.outputs.host }}
    environment:
      name: site
      url: https://${{ steps.ship.outputs.host }}/${{ github.ref_name }}/${{ env.STAGE }}?region=${{ vars.REGION }}&price=${{ vars.PRICE }}
    steps:
      - id: ship
        run: |
          echo host=ship.example.org >> "$GITHUB_OUTPUT"
          echo STAGE=after >> "$GITHUB_ENV"
  each:
    runs-on: ubuntu-latest
    needs: deploy
    strategy:
      matrix:
        os: [linux, mac]
    environment:
      name: quiet
      url: http://${{ needs.deploy.outputs.host }}/${{ matrix.os }}
    steps:
      - run: "true"
  failed:
    runs-on: ubuntu-latest
    environment:
      name: quiet
      url: https://example.org/${{ steps.half.outputs.done }}
    steps:
      - id: half
        run: echo done=half >> "$GITHUB_OUTPUT"
      - run: exit 1
  script:
    runs-on: ubuntu-latest
    environment:
      name: quiet
      url: ${{ steps.say.outputs.url }}
    steps:
      - id: say
        run: echo "url=javascript:alert(1)" >> "$GITHUB_OUTPUT"
  secret:
    runs-on: ubuntu-latest
    environment:
      name: quiet
      url: https://example.org/?key=${{ steps.say.outputs.key }}
    steps:
      - id: say
        env:
          KEY: ${{ secrets.MATRIX_DB }}
        run: echo "key=$KEY" >> "$GITHUB_OUTPUT"
  empty:
    runs-on: ubuntu-latest
    environment:
      name: quiet
      url: ${{ steps.say.outputs.url }}
    steps:
      - id: say
        run: "true"
  only-secrets:
    runs-on: ubuntu-latest
    environment:
      name: quiet
      url: https://example.org/none
      deployment: ${{ github.ref_name != 'main' }}
    steps:
      - run: "true"
  after-a-deploy:
    runs-on: ubuntu-latest
    needs: deploy
    environment:
      name: quiet
      url: https://example.org/none
      deployment: ${{ needs.deploy.result != 'success' && matrix.os != 'none' }}
    steps:
      - run: "true"
  undecided:
    runs-on: ubuntu-latest
    needs: deploy
    environment:
      name: quiet
      deployment: ${{ needs.deploy.outputs.host }}
    steps:
      - run: echo it ran
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        let id = ran.pipeline.id;
        let detail = ran.get(&format!("/pipelines/{id}")).await;
        let shown = detail["stages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|stage| stage["jobs"].as_array().unwrap())
            .map(|job| {
                (
                    job["name"].as_str().unwrap().trim_start_matches("ci/"),
                    (
                        job["status"].as_str().unwrap(),
                        job["environment_url"].as_str(),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let deployed = "https://ship.example.org/main/after?region=eu-west&price=\
                        5$%20${MATRIX_DB}%20${CI_REF_NAME}%20${OTHER}";
        let expected = [
            ("deploy", ("success", Some(deployed))),
            (
                "each [os=linux]",
                ("success", Some("http://ship.example.org/linux")),
            ),
            (
                "each [os=mac]",
                ("success", Some("http://ship.example.org/mac")),
            ),
            ("failed", ("failed", Some("https://example.org/half"))),
            ("script", ("success", None)),
            ("secret", ("success", None)),
            ("empty", ("success", None)),
            ("only-secrets", ("success", None)),
            ("after-a-deploy", ("success", None)),
            ("undecided", ("failed", None)),
        ];
        assert_eq!(shown, expected.into(), "{runner}");
        for (job, said) in [
            (
                "script",
                Some("environment.url was not kept: only http:// and https://"),
            ),
            (
                "secret",
                Some("environment.url was not kept: it holds the value of a secret"),
            ),
            (
                "undecided",
                Some(
                    "environment.deployment must be true or false, and \
                     `${{ needs.deploy.outputs.host }}` gives `ship.example.org`",
                ),
            ),
            ("deploy", None),
            ("empty", None),
            ("only-secrets", None),
        ] {
            let log = log_of(&ran.db, ran.jobs[job].id).await;
            match said {
                Some(said) => assert!(log.contains(said), "{runner}: {job}: {log}"),
                None => assert!(!log.contains("environment."), "{runner}: {job}: {log}"),
            }
            assert!(!log.contains("s3cr3t") && !log.contains("it ran"), "{log}");
        }
        // It is no output of the job, and the job's outputs are what they were.
        let outputs = |job: &str| ran.jobs[job].outputs.clone();
        assert_eq!(
            outputs("deploy").as_deref(),
            Some(r#"{"host":"ship.example.org"}"#),
            "{runner}"
        );
        for job in ["failed", "script", "secret", "only-secrets"] {
            assert_eq!(outputs(job), None, "{runner}: {job}");
        }
        // The failed job ended last or not: it deployed nothing.
        let environments = ran.get("/actions/environments").await;
        let url = |name: &str| {
            let mut all = environments.as_array().unwrap().iter();
            let found = all.find(|environment| environment["name"] == name);
            found.unwrap()["url"].as_str().map(str::to_owned)
        };
        assert_eq!(url("site").as_deref(), Some(deployed), "{runner}");
        let of_the_variants = url("quiet").unwrap();
        assert!(
            of_the_variants.starts_with("http://ship.example.org/"),
            "{runner}: {of_the_variants}"
        );
    }
}

/// The inputs of a run in `environment.url`, and in `environment.deployment`, where a
/// boolean one is a boolean.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_environment_reads_the_inputs_of_the_run() {
    let workflow = r#"
on:
  workflow_dispatch:
    inputs:
      where:
        type: string
      record:
        type: boolean
jobs:
  deploy:
    runs-on: ubuntu-latest
    environment:
      name: site
      url: https://${{ inputs.where }}.example.org/${{ github.event.inputs.where }}
      deployment: ${{ inputs.record }}
    steps:
      - run: "true"
"#;
    let address = "https://staging.example.org/staging";
    for (runner, record, expected) in [
        ("embedded", "true", Some(address)),
        ("external", "true", Some(address)),
        ("embedded", "false", None),
    ] {
        let inputs = [("where", "staging"), ("record", record)];
        let ran = run_started_by(runner, workflow, Started::Dispatch(&inputs)).await;
        let job = &ran.jobs["deploy"];
        assert_eq!(job.status, "success", "{runner}: {:?}", job.log);
        assert_eq!(
            job.environment_url.as_deref(),
            expected,
            "{runner} {record}"
        );
        assert_eq!(job.environment_name.as_deref(), Some("site"));
    }
}

/// An address an old runner gives is kept as any other, and the log says what such a
/// runner does not do. A job that is run again starts without one.
#[tokio::test]
async fn an_old_runner_gives_the_address_of_a_job_that_succeeded() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "address").await;
    let context = serde_json::json!({
        "outputs": { "environment.url": "https://example.org/${STAGE}" },
        "env_outputs": { "environment.url": "https://example.org/${{ env.STAGE }}" },
    });
    let mut jobs = Vec::new();
    for name in ["first", "second"] {
        let job_id = job(&db, seeded.stage_id, name, &["Deploy"]).await;
        rg_db::ops::pipeline_step_ops::set_job_context(&db, job_id, &context.to_string())
            .await
            .unwrap();
        jobs.push(job_id);
    }
    for (job_id, protocol, is_old) in [(jobs[0], "9", true), (jobs[1], "10", false)] {
        let handed = poll(&base, &seeded, Some(protocol)).await;
        let handed = handed.json::<serde_json::Value>().await.unwrap();
        let of_env = if is_old { "outputs" } else { "env_outputs" };
        assert_eq!(handed["outputs"], context[of_env], "protocol {protocol}");
        let started = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/start",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::OK);
        let finished = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{job_id}/finish",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, protocol)
            .json(&serde_json::json!({
                "status": "success",
                "exit_code": 0,
                "outputs": { "environment.url": "https://example.org/after" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(finished.status(), StatusCode::OK);
        let read = || async {
            let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
                .await
                .unwrap();
            job.unwrap()
        };
        let ended = read().await;
        assert_eq!(
            ended.environment_url.as_deref(),
            Some("https://example.org/after"),
            "protocol {protocol}"
        );
        assert_eq!(ended.outputs, None);
        let log = log_of(&db, job_id).await;
        for said in [
            "environment.url read the variables of the workflow's own env:",
            "if the job failed, it has no environment.url",
        ] {
            assert_eq!(log.contains(said), is_old, "protocol {protocol}: {log}");
        }
        assert!(!log.contains("outputs:"), "{log}");

        rg_db::ops::pipeline_step_ops::reset_job_steps(&db, job_id)
            .await
            .unwrap();
        assert_eq!(read().await.environment_url, None);
    }
}

/// Review 301 (#6) + Review 309 (#8.1): real `rg_ci::CiEngine` expansion
/// (`expand_actions` + `to_ci_config`) of composite and JS `pre` +
/// `continue-on-error` workflows respects runner protocol gates (`protocol 7`
/// -> 426, `protocol 8` -> 200 for JS output forwarding, `protocol 9` -> 200
/// for composite status-scoped conditions) and executes end-to-end through the
/// real external runner (`rg-runner`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composite_and_js_continue_on_error_steps_respect_runner_protocol() {
    use rg_db::entities::pipeline_job;
    use sea_orm::EntityTrait;

    let (db, dir) = crate::common::setup_test_db().await;
    // Give the external runner its own workspace ids, as in run_within.
    db.execute_unprepared(&format!(
        "INSERT INTO sqlite_sequence (name, seq) VALUES ('pipeline_jobs', {})",
        3_000_000 + i64::from(std::process::id()) * 10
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
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (owner_token, _) = register_full(&base, "coe-proto", "coe-proto@example.test").await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": "coe", "is_private": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    // Commit real local JS + composite actions and one workflow so `CiEngine`
    // itself runs `expand_actions` + `to_ci_config` and writes the jobs.
    let js_action = "\
outputs:
  val:
    description: result
runs:
  using: node20
  pre: pre.js
  main: main.js
";
    let comp_action = "\
runs:
  using: composite
  steps:
    - name: fail
      shell: sh
      run: exit 1
    - name: on-fail
      shell: sh
      if: failure()
      run: echo caught
";
    let workflow = "\
on: workflow_dispatch
jobs:
  js-coe:
    runs-on: ubuntu-latest
    steps:
      - id: js
        uses: ./.github/actions/js
        continue-on-error: true
      - run: echo \"val=${{ steps.js.outputs.val }}\"
  comp-coe:
    runs-on: ubuntu-latest
    steps:
      - id: comp
        uses: ./.github/actions/comp
        continue-on-error: true
      - name: Check
        run: echo \"out=${{ steps.comp.outcome }}/${{ steps.comp.conclusion }}\"
  builtin-coe:
    runs-on: ubuntu-latest
    steps:
      - uses: ./.github/actions/upload
        continue-on-error: true
";
    let upload = "runs:
  using: composite
  steps:
    - uses: actions/upload-artifact@v4
      with:
        name: pkg
        path: out.txt
";
    for (path, content) in [
        (".github/actions/upload/action.yml", upload),
        (".github/actions/js/action.yml", js_action),
        (".github/actions/js/pre.js", "console.log('pre');\n"),
        (".github/actions/js/main.js", "console.log('main');\n"),
        (".github/actions/comp/action.yml", comp_action),
        (".gitea/workflows/ci.yml", workflow),
    ] {
        let res = client
            .post(format!("{base}/api/v1/repos/coe-proto/coe/contents/{path}"))
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({
                "branch": "main",
                "content": content,
                "message": format!("add {path}"),
            }))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "{path}: {}", res.status());
    }

    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "coe-proto-runner",
        r#"["ubuntu-latest"]"#,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let poll_proto = |protocol: &str| {
        let client = client.clone();
        let base = base.clone();
        let token = runner_token.clone();
        let runner_id = runner.id;
        let proto = protocol.to_string();
        async move {
            client
                .get(format!(
                    "{base}/api/v1/runners/{runner_id}/jobs/poll?timeout=10"
                ))
                .bearer_auth(token)
                .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, proto)
                .send()
                .await
                .unwrap()
        }
    };

    // Put the three calls in the same stage so none waits on another workflow.
    let dispatched = client
        .post(format!("{base}/api/v1/repos/coe-proto/coe/pipelines"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "ref": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(dispatched.status(), StatusCode::CREATED);
    let jobs = pipeline_job::Entity::find().all(&db).await.unwrap();
    let js_job = jobs
        .iter()
        .find(|j| j.name.ends_with("js-coe"))
        .expect("expanded js-coe job");
    let comp_job = jobs
        .iter()
        .find(|j| j.name.ends_with("comp-coe"))
        .expect("expanded comp-coe job");

    let builtin = jobs
        .iter()
        .find(|j| j.name.ends_with("builtin-coe"))
        .unwrap();
    assert_eq!(js_job.stage_id, builtin.stage_id);
    assert_eq!(comp_job.stage_id, builtin.stage_id);
    assert_eq!(builtin.status, "pending", "{:?}", builtin.log);
    // Poll each job separately to check its minimum protocol.
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'manual' WHERE id IN ({}, {})",
        comp_job.id, js_job.id
    ))
    .await
    .unwrap();

    for protocol in ["9", "10", "11", "12"] {
        let response = poll_proto(protocol).await;
        assert_eq!(
            response.status(),
            StatusCode::UPGRADE_REQUIRED,
            "{protocol}"
        );
        assert!(response.text().await.unwrap().contains("13"));
    }
    let response = poll_proto("13").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"], builtin.id);
    assert_eq!(body["actions"][0]["continue_on_error"], true);
    serde_json::from_value::<rg_runner::api::PollJobResponse>(body).unwrap();

    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'pending' WHERE id = {}",
        js_job.id
    ))
    .await
    .unwrap();
    // Protocol 7 (< TEXT_OUTPUTS_PROTOCOL = 8) must get 426 on real expanded JS job.
    let old = poll_proto(&(rg_core::ci::TEXT_OUTPUTS_PROTOCOL - 1).to_string()).await;
    assert_eq!(old.status(), StatusCode::UPGRADE_REQUIRED);

    // Protocol 8+ can claim the real expanded JS job.
    let ok = poll_proto(&rg_core::ci::TEXT_OUTPUTS_PROTOCOL.to_string()).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body = ok.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"].as_i64(), Some(js_job.id));

    // Restore `comp-coe` to pending: protocol 9 accepts it without 426.
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'pending' WHERE id = {}",
        comp_job.id
    ))
    .await
    .unwrap();
    let claimed_p9 = poll_proto("9").await;
    assert_eq!(claimed_p9.status(), StatusCode::OK);
    let body_p9 = claimed_p9.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body_p9["job_id"].as_i64(), Some(comp_job.id));

    // Run the same composite end-to-end through the external runner.
    let run_job_id = comp_job.id;
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'pending', runner_id = NULL, started_at = NULL WHERE id = {run_job_id}"
    )).await.unwrap();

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
    let finished_job = loop {
        let current = rg_db::ops::pipeline_ops::get_job(&db, run_job_id)
            .await
            .unwrap()
            .unwrap();
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&current.status) {
            break current;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the external runner job never ended: {}",
            current.status
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(finished_job.status, "success", "{:?}", finished_job.log);
    let mut rows = Vec::new();
    for number in 1..=5 {
        let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, run_job_id, number)
            .await
            .unwrap()
            .unwrap();
        rows.push((step.status, step.conclusion));
        if number == 3 {
            let log = step.log.as_deref().unwrap_or("");
            assert!(log.contains("caught"), "{log}");
        } else if number == 5 {
            let log = step.log.as_deref().unwrap_or("");
            assert!(log.contains("out=failure/success"), "{log}");
        }
    }
    assert_eq!(
        rows,
        [
            ("success".to_string(), Some("success".to_string())),
            ("failure".to_string(), Some("success".to_string())),
            ("success".to_string(), Some("success".to_string())),
            ("failure".to_string(), Some("success".to_string())),
            ("success".to_string(), Some("success".to_string())),
        ]
    );
}

/// card_d61ee4bcf922: `python-publish.yml`-style build → download (no `dist/dist`),
/// multiple uploads in one job, spaced names (`SARIF file`), `${{ github.workspace }}`,
/// `retention-days`, `include-hidden-files: false` vs default `true`,
/// `if-no-files-found: warn|ignore`, normal relative symlinks, and public download
/// `Content-Disposition` — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_publish_and_multi_upload_download_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: |
          mkdir -p dist target out/node_modules/.bin out/node_modules/pkg out/lib
          echo wheel-v1 > dist/pkg-1.0.whl
          echo hidden-dist > dist/.hidden
          echo jar-v1 > target/app.jar
          echo visible-out > out/visible.txt
          echo hidden-out > out/.env
          echo cli-body > out/node_modules/pkg/cli.js
          ln -s ../pkg/cli.js out/node_modules/.bin/cli
          echo elf-body > out/lib/libfoo.so.1
          ln -s libfoo.so.1 out/lib/libfoo.so
      - id: up_dist
        uses: actions/upload-artifact@v4
        with:
          name: python-package-distributions
          path: dist/
          retention-days: 5
          compression-level: 6
      - uses: actions/upload-artifact@v4
        with:
          name: SARIF file
          path: ${{ github.workspace }}/target/*.jar
      - uses: actions/upload-artifact@v4
        with:
          name: symlinks-and-hidden
          path: out/
          include-hidden-files: true
      - uses: actions/upload-artifact@v4
        with:
          name: empty-warn
          path: does-not-exist/
          if-no-files-found: warn
      - uses: actions/upload-artifact@v4
        with:
          name: empty-ignore
          path: does-not-exist/
          if-no-files-found: ignore
      - run: |
          rm -rf dist target out
          echo "uploaded-id [${{ steps.up_dist.outputs.artifact-id }}]"

  publish:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - id: dl_dist
        uses: actions/download-artifact@v4
        with:
          name: python-package-distributions
          path: ${{ github.workspace }}/dist
      - id: dl_sarif
        uses: actions/download-artifact@v4
        with:
          name: SARIF file
          path: sarif
      - uses: actions/download-artifact@v4
        with:
          name: symlinks-and-hidden
          path: links
      - run: |
          test ! -e dist/dist
          test ! -e dist/.hidden
          echo "whl [$(cat dist/pkg-1.0.whl)]"
          echo "jar [$(cat sarif/app.jar)]"
          echo "hidden [$(cat links/.env)]"
          echo "link-cli [$(cat links/node_modules/.bin/cli)]"
          echo "link-so [$(cat links/lib/libfoo.so)]"
          echo "dl-dist [${{ steps.dl_dist.outputs.download-path }}]"
          echo "dl-sarif [${{ steps.dl_sarif.outputs.download-path }}]"
          echo "pwd [$(pwd)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let build_log = ran.log("build");
        // L1: exactly ONE empty-match warning (from `empty-warn`); `empty-ignore` must not warn.
        assert_eq!(
            build_log.matches("warning: nothing was published").count(),
            1,
            "{runner}: expected exactly 1 empty-match warning (ignore must not warn):\n{build_log}"
        );
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        let dist_row = rows
            .iter()
            .find(|a| a.name == "python-package-distributions")
            .expect("dist artifact row");
        // L1: artifact-id output must match the exact DB row id.
        assert!(
            build_log.contains(&format!("uploaded-id [{}]", dist_row.id)),
            "{runner}: artifact-id output must equal DB row id {}:\n{build_log}",
            dist_row.id
        );
        let pub_log = ran.log("publish");
        for expected in [
            "whl [wheel-v1]",
            "jar [jar-v1]",
            "hidden [hidden-out]",
            "link-cli [cli-body]",
            "link-so [elf-body]",
        ] {
            assert!(
                pub_log.contains(expected),
                "{runner}: missing `{expected}` in:\n{pub_log}"
            );
        }
        // L1: download-path outputs must match the actual workspace subdirectories.
        let pwd = pub_log
            .lines()
            .find_map(|l| l.strip_prefix("pwd [")?.strip_suffix(']'))
            .expect("pwd line");
        assert!(
            pub_log.contains(&format!("dl-dist [{pwd}/dist]")),
            "{runner}: dl_dist download-path must equal {pwd}/dist:\n{pub_log}"
        );
        assert!(
            pub_log.contains(&format!("dl-sarif [{pwd}/sarif]")),
            "{runner}: dl_sarif download-path must equal {pwd}/sarif:\n{pub_log}"
        );

        // L1: verify BOTH lower and upper bounds of retention-days=5 relative to created_at.
        let expires = chrono::DateTime::<chrono::Utc>::from(dist_row.expires_at.expect("expires"));
        let created = dist_row.created_at;
        let expected_expiry = created + chrono::Duration::days(5);
        assert!(
            expires >= expected_expiry - chrono::Duration::minutes(2)
                && expires <= expected_expiry + chrono::Duration::minutes(2),
            "{runner}: retention-days=5 expiry {expires} out of range around {expected_expiry}"
        );

        let sarif_row = rows
            .iter()
            .find(|a| a.name == "SARIF file")
            .expect("SARIF file row");
        let dl = reqwest::Client::new()
            .get(format!(
                "{}/api/v1/artifacts/{}/download",
                ran.base, sarif_row.id
            ))
            .bearer_auth(&ran.token)
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status(), StatusCode::OK, "{runner}");
        let disp = dl
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            disp.contains("SARIF%20file"),
            "{runner}: unexpected Content-Disposition: {disp}"
        );
    }
}

/// card_d61ee4bcf922: matrix with `pattern`, `merge-multiple` (`false` vs `true`),
/// single-match pattern (directly into `path`, per `actions/download-artifact` v8.0.2),
/// zero-match pattern (success), missing named artifact (failure),
/// `if-no-files-found: error` (failure), and `overwrite: false` warning naming the
/// earlier job vs `overwrite: true` (no warning) — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn matrix_pattern_merge_multiple_and_overwrite_warning_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        os: [linux, mac]
    steps:
      - run: |
          mkdir -p dist
          echo "from-${{ matrix.os }}" > "dist/${{ matrix.os }}.txt"
      - uses: actions/upload-artifact@v4
        with:
          name: dist-${{ matrix.os }}
          path: dist/

  first_owner:
    runs-on: ubuntu-latest
    steps:
      - run: echo v1 > a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: shared-name
          path: a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: shared-name
          path: a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: overwritten-name
          path: a.txt

  second_owner:
    needs: first_owner
    runs-on: ubuntu-latest
    steps:
      - run: echo v2 > a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: shared-name
          path: a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: overwritten-name
          path: a.txt
          overwrite: true

  collect:
    needs: [build, second_owner]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          pattern: dist-*
          path: sep
          merge-multiple: false
      - uses: actions/download-artifact@v4
        with:
          pattern: dist-*
          path: merged
          merge-multiple: true
      - uses: actions/download-artifact@v4
        with:
          pattern: dist-linux
          path: single
          merge-multiple: false
      - uses: actions/download-artifact@v4
        with:
          pattern: win-*
          path: empty
      - uses: actions/download-artifact@v4
        with:
          name: shared-name
          path: latest
      - run: |
          echo "sep-linux [$(cat sep/dist-linux/linux.txt)]"
          echo "sep-mac [$(cat sep/dist-mac/mac.txt)]"
          echo "merged-linux [$(cat merged/linux.txt)]"
          echo "merged-mac [$(cat merged/mac.txt)]"
          echo "single [$(cat single/linux.txt)]"
          test ! -e single/dist-linux
          echo "latest [$(cat latest/a.txt)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let first_log = ran.log("first_owner");
        assert!(
            first_log
                .contains("artifact 'shared-name' was already uploaded by job 'ci/first_owner'"),
            "{runner}: Round 2 6a: same-job duplicate upload with overwrite=false must warn:\n{first_log}"
        );
        let second_log = ran.log("second_owner");
        assert!(
            second_log
                .contains("artifact 'shared-name' was already uploaded by job 'ci/first_owner'"),
            "{runner}: overwrite=false must warn with other job name:\n{second_log}"
        );
        assert!(
            !second_log.contains("artifact 'overwritten-name' was already uploaded"),
            "{runner}: overwrite=true must not warn:\n{second_log}"
        );
        let collect_log = ran.log("collect");
        for expected in [
            "sep-linux [from-linux]",
            "sep-mac [from-mac]",
            "merged-linux [from-linux]",
            "merged-mac [from-mac]",
            "single [from-linux]",
            "latest [v2]",
        ] {
            assert!(
                collect_log.contains(expected),
                "{runner}: missing `{expected}` in:\n{collect_log}"
            );
        }
    }

    // Missing named artifact and if-no-files-found: error must fail their jobs.
    let failing = r#"
on: push
jobs:
  no_files_err:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/upload-artifact@v4
        with:
          name: missing-files
          path: nonexistent/
          if-no-files-found: error
  missing_dl:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: never-uploaded
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, failing).await;
        assert_eq!(ran.pipeline.status, "failed", "{runner}");
        assert_eq!(ran.jobs["no_files_err"].status, "failed", "{runner}");
        assert_eq!(ran.jobs["missing_dl"].status, "failed", "{runner}");
        assert!(
            ran.log("missing_dl").contains("never-uploaded"),
            "{runner}: {}",
            ran.log("missing_dl")
        );
    }
}

/// card_d61ee4bcf922: a failing job uploads its test report with `if: always()`,
/// and a downstream job with `if: always()` downloads it — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_job_uploads_report_with_if_always_and_downstream_downloads_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  tests:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p reports
          echo "<testsuite failures='1'/>" > reports/junit.xml
          exit 1
      - uses: actions/upload-artifact@v4
        if: always()
        with:
          name: test-report
          path: reports/
  inspect:
    needs: tests
    if: always()
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: test-report
          path: fetched
      - run: echo "report [$(cat fetched/junit.xml)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "failed", "{runner}");
        assert_eq!(ran.jobs["tests"].status, "failed", "{runner}");
        assert_eq!(ran.jobs["inspect"].status, "success", "{runner}");
        let log = ran.log("inspect");
        assert!(
            log.contains("report [<testsuite failures='1'/>]"),
            "{runner}: missing downloaded failure report in:\n{log}"
        );
    }
}

/// card_d61ee4bcf922: a runner below protocol 11 is never handed a job with
/// `BuiltIn::Upload` or `BuiltIn::Download`, gets the ordinary job behind it
/// instead, logs why the waiting job waits, and gets 426 when only the
/// protocol-11 job remains.
#[tokio::test]
async fn old_runner_is_refused_protocol_11_artifact_jobs_with_426_and_log_notice() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "p11-gate").await;
    let p11_job = job(&db, seeded.stage_id, "publish", &["echo hi"]).await;
    let ordinary_job = job(&db, seeded.stage_id, "lint", &["echo ok"]).await;
    let context = serde_json::json!({
        "actions": [{
            "after": 0,
            "uses": "actions/download-artifact@v4",
            "condition": "success()",
            "does": { "download": { "name": "dist", "path": "dist", "merge": false } },
        }],
    });
    rg_db::ops::pipeline_step_ops::set_job_context(&db, p11_job, &context.to_string())
        .await
        .unwrap();

    // Protocol 10 runner skips p11_job and takes ordinary_job behind it.
    let first = poll(&base, &seeded, Some("10")).await;
    assert_eq!(first.status(), StatusCode::OK);
    let body = first.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"], ordinary_job);

    // L1: waiting p11_job's log explains BOTH the reason and protocol 11 together.
    let wait_log = log_of(&db, p11_job).await;
    assert!(
        wait_log.contains("downloads artifacts or publishes artifacts between steps")
            && wait_log.contains("protocol 11"),
        "waiting job log should name both the reason and protocol 11:\n{wait_log}"
    );

    // Finish ordinary_job so only p11_job remains.
    let start = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{ordinary_job}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let finish = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{ordinary_job}/finish",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .json(&serde_json::json!({ "status": "success", "exit_code": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(finish.status(), StatusCode::OK);

    // Protocol 10 runner now receives 426 naming p11_job.
    let refused = poll(&base, &seeded, Some("10")).await;
    assert_eq!(refused.status(), StatusCode::UPGRADE_REQUIRED);
    let msg = refused.json::<serde_json::Value>().await.unwrap()["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        msg.contains(&format!("job #{p11_job}")) && msg.contains("protocol 11"),
        "{msg}"
    );

    // Protocol 11 runner receives p11_job.
    let accepted = poll(&base, &seeded, Some("11")).await;
    assert_eq!(accepted.status(), StatusCode::OK);
    let body = accepted.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"], p11_job);
}

/// card_d61ee4bcf922: runner artifact list and download endpoints stay strictly
/// within the job's own pipeline — another pipeline of the same repository, an
/// expired artifact, and a nonexistent id all answer 404.
#[tokio::test]
async fn runner_artifact_routes_stay_strictly_within_the_jobs_own_pipeline() {
    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "pipe-scope").await;
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;

    // Pipeline A (seeded) gets one live artifact.
    let job_a = job(&db, seeded.stage_id, "build-a", &["echo a"]).await;
    let storage = rg_core::blob_storage::LocalBlobStorage::new(&repo_root);
    let tmp = tempfile::tempdir().unwrap();
    let f_a = tmp.path().join("a.tar");
    std::fs::write(&f_a, b"pipeline-a-bytes").unwrap();
    let art_a = rg_core::artifact::publish_from_file(
        &db,
        &storage,
        repo_id,
        job_a,
        "from-a",
        &f_a,
        16,
        None,
        Some(chrono::Utc::now() + chrono::Duration::days(5)),
        &Default::default(),
    )
    .await
    .unwrap();

    // Pipeline B in the SAME repository gets one live artifact, one expired artifact,
    // and one active job assigned to the runner.
    let pipe_b = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage_b = rg_db::ops::pipeline_ops::create_stage(&db, pipe_b.id, "s", 0)
        .await
        .unwrap();
    let job_b_prev = job(&db, stage_b.id, "build-b", &["echo b"]).await;
    let f_b = tmp.path().join("b.tar");
    std::fs::write(&f_b, b"pipeline-b-bytes").unwrap();
    let art_b = rg_core::artifact::publish_from_file(
        &db,
        &storage,
        repo_id,
        job_b_prev,
        "from-b",
        &f_b,
        16,
        None,
        Some(chrono::Utc::now() + chrono::Duration::days(5)),
        &Default::default(),
    )
    .await
    .unwrap();
    let f_exp = tmp.path().join("exp.tar");
    std::fs::write(&f_exp, b"expired-b-bytes!").unwrap();
    let art_exp = rg_core::artifact::publish_from_file(
        &db,
        &storage,
        repo_id,
        job_b_prev,
        "expired-b",
        &f_exp,
        16,
        None,
        Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        &Default::default(),
    )
    .await
    .unwrap();

    // Settle earlier jobs so poll picks job_b.
    for done in [job_a, job_b_prev] {
        rg_db::ops::pipeline_ops::update_job_result(
            &db,
            done,
            "success",
            Some(0),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    }
    let job_b = job(&db, stage_b.id, "consume-b", &["echo c"]).await;
    let polled = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled.status(), StatusCode::OK);
    let polled = polled.json::<serde_json::Value>().await.unwrap();
    assert_eq!(polled["job_id"], job_b);
    let attempt = polled["attempt"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let start = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{job_b}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);

    // List sees ONLY art_b.
    let listed = rg_runner::api::list_job_artifacts(
        &client,
        &base,
        seeded.runner_id,
        rg_core::ci::ClaimedJob {
            id: job_b,
            attempt: Some(attempt),
        },
        &seeded.runner_token,
    )
    .await
    .unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, art_b.id);
    assert_eq!(listed[0].name, "from-b");

    // Foreign pipeline artifact, expired artifact, and missing id all answer 404.
    for blocked_id in [art_a.id, art_exp.id, 999_999_999] {
        let resp = client
            .get(format!(
                "{base}/api/v1/runners/{}/jobs/{job_b}/artifacts/{blocked_id}",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "artifact {blocked_id} should be 404"
        );
    }

    // Own pipeline live artifact downloads cleanly.
    let dl = client
        .get(format!(
            "{base}/api/v1/runners/{}/jobs/{job_b}/artifacts/{}",
            seeded.runner_id, art_b.id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(dl.bytes().await.unwrap().as_ref(), b"pipeline-b-bytes");
}

/// card_d61ee4bcf922: a symlink pointing outside the destination inside an
/// artifact archive fails the `download-artifact` step naming the symlink on
/// both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn escaping_symlink_in_downloaded_artifact_fails_step_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  make:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p out
          ln -s ../outside out/escape-link
      - uses: actions/upload-artifact@v4
        with:
          name: evil-link
          path: out/
  use_it:
    needs: make
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: evil-link
          path: landed
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "failed", "{runner}");
        assert_eq!(ran.jobs["make"].status, "success", "{runner}");
        assert_eq!(ran.jobs["use_it"].status, "failed", "{runner}");
        let log = ran.log("use_it");
        assert!(
            log.contains("escape-link") && log.contains("../outside"),
            "{runner}: log must name escaping symlink and target:\n{log}"
        );
    }
}

/// card_d61ee4bcf922: live Docker test — `build` and `publish` both run inside
/// `alpine:3.20` containers, passing artifacts through `upload-artifact` and
/// `download-artifact` on both the embedded and external runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a live Docker daemon with alpine:3.20"]
async fn docker_live_upload_and_download_between_jobs_in_containers() {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: alpine:3.20
    steps:
      - run: |
          mkdir -p dist
          echo "built-in-docker" > dist/pkg.whl
      - uses: actions/upload-artifact@v4
        with:
          name: python-package-distributions
          path: dist/
  publish:
    needs: build
    runs-on: ubuntu-latest
    container:
      image: alpine:3.20
    steps:
      - id: dl
        uses: actions/download-artifact@v4
        with:
          name: python-package-distributions
          path: downloaded-dist/
      - run: |
          test ! -e downloaded-dist/dist
          echo "docker-got [$(cat downloaded-dist/pkg.whl)] at [${{ steps.dl.outputs.download-path }}]"
"#;
    for runner in RUNNERS {
        let ran = run_within_options(
            Default::default(),
            true,
            runner,
            &[],
            workflow,
            Started::Push,
        )
        .await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let log = ran.log("publish");
        assert!(
            log.contains("docker-got [built-in-docker] at [/workspace/downloaded-dist]"),
            "{runner}: missing container download output:\n{log}"
        );
    }
}

/// H3: a single `actions/upload-artifact` followed by later steps runs in place
/// so edits, deletions or failures in later steps cannot alter or drop what it
/// captured — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_job_single_upload_captures_snapshot_before_edit_delete_or_failure_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  edited:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p dist
          echo v1 > dist/a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: snap-edit
          path: dist/
      - run: echo v2 > dist/a.txt

  deleted:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p dist
          echo kept > dist/b.txt
      - uses: actions/upload-artifact@v4
        with:
          name: snap-del
          path: dist/
      - run: rm -rf dist

  fails_after:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p dist
          echo before-fail > dist/c.txt
      - uses: actions/upload-artifact@v4
        with:
          name: snap-fail
          path: dist/
      - run: exit 1

  verify:
    needs: [edited, deleted, fails_after]
    if: always()
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: snap-edit
          path: got-edit
      - uses: actions/download-artifact@v4
        with:
          name: snap-del
          path: got-del
      - uses: actions/download-artifact@v4
        with:
          name: snap-fail
          path: got-fail
      - run: |
          echo "edit [$(cat got-edit/a.txt)]"
          echo "del [$(cat got-del/b.txt)]"
          echo "fail [$(cat got-fail/c.txt)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.jobs["edited"].status, "success", "{runner}");
        assert_eq!(ran.jobs["deleted"].status, "success", "{runner}");
        assert_eq!(ran.jobs["fails_after"].status, "failed", "{runner}");
        assert_eq!(ran.jobs["verify"].status, "success", "{runner}");
        let log = ran.log("verify");
        for expected in ["edit [v1]", "del [kept]", "fail [before-fail]"] {
            assert!(
                log.contains(expected),
                "{runner}: missing `{expected}` in:\n{log}"
            );
        }
    }
}

/// Push `workflow` into a fresh `external_runners = true` app without starting
/// any runner, register a runner for `ubuntu-latest`, and wait until at least
/// one job is queued so callers can test real protocol-10 vs protocol-11 polls.
async fn push_workflow_for_poll(
    workflow: &str,
) -> (
    String,
    rg_db::DatabaseConnection,
    i64,
    String,
    tempfile::TempDir,
) {
    let (db, dir) = crate::common::setup_test_db().await;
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
    state.external_runners = true;
    state.allow_host_runner = false;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (token, _) = register_full(&base, "poller", "poller@example.com").await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "ci" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let pushed = client
        .post(format!(
            "{base}/api/v1/repos/poller/ci/contents/.gitea/workflows/ci.yml"
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "branch": "main",
            "content": workflow,
            "message": "ci",
        }))
        .send()
        .await
        .unwrap();
    assert!(pushed.status().is_success());

    let (registered, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "poller-runner",
        r#"["ubuntu-latest"]"#,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Wait for the background trigger to persist the pipeline and pending jobs.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (pipelines, _) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 10)
                .await
                .unwrap();
        if let Some(p) = pipelines.first() {
            let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, p.id)
                .await
                .unwrap();
            if !jobs.is_empty() {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for workflow pipeline jobs"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    (base, db, registered.id, runner_token, dir)
}

/// H4: in a workflow containing `actions/download-artifact`, producer jobs with
/// even a single simple trailing `actions/upload-artifact` require runner
/// protocol 11 so mixed protocol-10 producers never omit the PAX root header;
/// and legacy format-10 archives without a PAX header unpack gracefully.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_workflow_requires_protocol_11_on_producers_and_legacy_archive_falls_back() {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: mkdir -p dist && echo whl > dist/pkg.whl
      - uses: actions/upload-artifact@v4
        with:
          name: dist
          path: dist/
  publish:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: dist
          path: dist/
      - run: cat dist/pkg.whl
"#;
    let (base, _db, runner_id, runner_token, _dir) = push_workflow_for_poll(workflow).await;
    let client = reqwest::Client::new();
    let poll_url = format!("{base}/api/v1/runners/{runner_id}/jobs/poll?timeout=1");

    // H4: protocol-10 runner must be refused (426) on the `build` producer job
    // because the workflow uses `actions/download-artifact`.
    let refused = client
        .get(&poll_url)
        .bearer_auth(&runner_token)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        StatusCode::UPGRADE_REQUIRED,
        "H4: producer in a download workflow must not be handed to a protocol-10 runner"
    );

    // Protocol-11 runner receives `build`.
    let accepted = client
        .get(&poll_url)
        .bearer_auth(&runner_token)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "11")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let body = accepted.json::<serde_json::Value>().await.unwrap();
    assert!(
        body["name"].as_str().unwrap_or_default().ends_with("build"),
        "{body}"
    );

    // Part B: real format-10 archive (no global PAX header) published for a
    // completed job and downloaded by a real protocol-11 consumer job unpacks
    // cleanly preserving full workspace-relative paths (`dist/dist/pkg.whl`).
    let wf_legacy = r#"
on: push
jobs:
  seed_job:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
  consume:
    needs: seed_job
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: legacy-dist
          path: dist/
      - run: echo "legacy [$(cat dist/dist/pkg.whl)]"
"#;
    let (base2, db2, runner_id2, runner_token2, dir2) = push_workflow_for_poll(wf_legacy).await;
    let polled_seed = client
        .get(format!(
            "{base2}/api/v1/runners/{runner_id2}/jobs/poll?timeout=1"
        ))
        .bearer_auth(&runner_token2)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "11")
        .send()
        .await
        .unwrap();
    assert_eq!(polled_seed.status(), StatusCode::OK);
    let seed_body = polled_seed.json::<serde_json::Value>().await.unwrap();
    let seed_job_id = seed_body["job_id"].as_i64().unwrap();
    let seed_attempt = seed_body["attempt"].as_i64().unwrap();
    let seed_claimed = rg_core::ci::ClaimedJob {
        id: seed_job_id,
        attempt: Some(seed_attempt),
    };
    let start_seed = client
        .post(format!(
            "{base2}/api/v1/runners/{runner_id2}/jobs/{seed_job_id}/start"
        ))
        .bearer_auth(&runner_token2)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, seed_attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start_seed.status(), StatusCode::OK);

    // Build a genuine format-10 archive with NO global PAX header.
    let legacy_tar = dir2.path().join("legacy10.tar");
    {
        let file = std::fs::File::create(&legacy_tar).unwrap();
        let mut builder = tar::Builder::new(file);
        let data = b"legacy-wheel";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "dist/pkg.whl", &data[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let staged = rg_runner::api::stage_artifact(
        &client,
        &base2,
        runner_id2,
        seed_claimed,
        &runner_token2,
        &legacy_tar,
    )
    .await
    .unwrap();
    rg_runner::api::publish_artifact_with_options(
        &client,
        &base2,
        runner_id2,
        seed_claimed,
        &runner_token2,
        "legacy-dist",
        &staged,
        None,
        false,
    )
    .await
    .unwrap();
    let finish_seed = client
        .post(format!(
            "{base2}/api/v1/runners/{runner_id2}/jobs/{seed_job_id}/finish"
        ))
        .bearer_auth(&runner_token2)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, seed_attempt.to_string())
        .json(&serde_json::json!({ "status": "success", "exit_code": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(finish_seed.status(), StatusCode::OK);

    // Now run the real protocol-11 external runner to execute `consume`.
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
        reqwest::Client::new(),
        base2.clone(),
        runner_id2,
        runner_token2,
        rg_runner::JobLimits::default(),
        async {
            drop(stopped.await);
        },
        std::time::Duration::from_millis(200),
    ));
    let seed_job_row = rg_db::ops::pipeline_ops::get_job(&db2, seed_job_id)
        .await
        .unwrap()
        .unwrap();
    let stage_row = rg_db::ops::pipeline_ops::get_stage_by_id(&db2, seed_job_row.stage_id)
        .await
        .unwrap()
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let consume_job = loop {
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db2, stage_row.pipeline_id)
            .await
            .unwrap();
        let consume = jobs
            .into_iter()
            .find(|j| j.name.ends_with("consume"))
            .expect("consume job");
        if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&consume.status) {
            break consume;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for consume job"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    stop.send(()).ok();
    drop(agent.await);
    assert_eq!(consume_job.status, "success", "{:?}", consume_job.log);
    assert!(
        consume_job
            .log
            .unwrap_or_default()
            .contains("legacy [legacy-wheel]"),
        "format-10 archive must unpack cleanly preserving full relative path"
    );
}

/// M1: a single upload whose name comes from `matrix.*` (with spaces) and whose
/// path reads `${{ env.OUT }}` modified via `GITHUB_ENV` must publish EXACTLY
/// once using the updated `OUT` directory — never twice — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn matrix_non_legacy_name_with_runtime_env_path_uploads_once_with_updated_env_on_both_runners(
) {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      OUT: old_dir
    strategy:
      matrix:
        label: ["SARIF file"]
    steps:
      - run: |
          mkdir -p old_dir new_dir
          echo from-old > old_dir/a.txt
          echo from-new > new_dir/a.txt
          echo "OUT=new_dir" >> "$GITHUB_ENV"
      - uses: actions/upload-artifact@v4
        with:
          name: ${{ matrix.label }}
          path: ${{ env.OUT }}
  check:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: SARIF file
          path: fetched
      - run: echo "got [$(cat fetched/a.txt)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "{runner}: M1 duplicate upload detected: {rows:?}"
        );
        assert_eq!(rows[0].name, "SARIF file");
        let log = ran.log("check");
        assert!(
            log.contains("got [from-new]"),
            "{runner}: upload must use runtime-updated env.OUT:\n{log}"
        );
    }
}

/// M2: a single upload whose `name:` reads an `env.*` variable written to
/// `$GITHUB_ENV` (e.g. changing `"dist"` to `"SARIF file"`) promotes to
/// protocol 11 so protocol-10 runners are refused and protocol-11 runners
/// accept the runtime name with spaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runtime_github_env_artifact_name_requires_protocol_11_and_accepts_spaces_on_both_runners()
{
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      ART: dist
    steps:
      - run: |
          mkdir -p out
          echo payload > out/report.txt
          echo "ART=SARIF file" >> "$GITHUB_ENV"
      - uses: actions/upload-artifact@v4
        with:
          name: ${{ env.ART }}
          path: out/
"#;
    let (base, _db, runner_id, runner_token, _dir) = push_workflow_for_poll(workflow).await;
    let client = reqwest::Client::new();
    let poll_url = format!("{base}/api/v1/runners/{runner_id}/jobs/poll?timeout=1");
    let refused = client
        .get(&poll_url)
        .bearer_auth(&runner_token)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        StatusCode::UPGRADE_REQUIRED,
        "M2: runtime env artifact name must be refused to protocol-10 runner"
    );
    let accepted = client
        .get(&poll_url)
        .bearer_auth(&runner_token)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "11")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);

    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{runner}: {rows:?}");
        assert_eq!(rows[0].name, "SARIF file", "{runner}");
    }
}

/// M3: when `environment.url` is the sole reader of `steps.<id>.outputs.artifact-id`
/// on a single simple upload, the upload runs on protocol 11 and populates the
/// deployment URL with the actual DB row id — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn environment_url_reads_single_upload_artifact_id_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  deploy:
    runs-on: ubuntu-latest
    environment:
      name: site
      url: https://example.org/builds/${{ steps.up.outputs.artifact-id }}
    steps:
      - run: mkdir -p dist && echo ok > dist/a.txt
      - id: up
        uses: actions/upload-artifact@v4
        with:
          name: bundle
          path: dist/
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{runner}");
        let expected_url = format!("https://example.org/builds/{}", rows[0].id);
        assert_eq!(
            ran.jobs["deploy"].environment_url.as_deref(),
            Some(expected_url.as_str()),
            "{runner}: M3 environment.url lost artifact-id"
        );
    }
}

/// M5: duplicate-name warning fires on the legacy single-upload path (both
/// runners) AND under concurrent HTTP uploads from two jobs of the same
/// pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_single_upload_and_concurrent_uploads_emit_duplicate_name_warning_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  first:
    runs-on: ubuntu-latest
    steps:
      - run: echo v1 > a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: bundle
          path: a.txt
  second:
    needs: first
    runs-on: ubuntu-latest
    steps:
      - run: echo v2 > a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: bundle
          path: a.txt
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        assert!(
            !ran.log("first").contains("already uploaded by job"),
            "{runner}: first uploader must not warn:\n{}",
            ran.log("first")
        );
        let second_log = ran.log("second");
        assert!(
            second_log.contains("artifact 'bundle' was already uploaded by job 'ci/first'"),
            "{runner}: M5 legacy single upload must warn on duplicate name:\n{second_log}"
        );
    }

    // Concurrent HTTP publish from two active jobs in one pipeline.
    let (base, db, _repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "m5-race").await;
    let job_1 = job(&db, seeded.stage_id, "first-race", &["echo 1"]).await;
    let job_2 = job(&db, seeded.stage_id, "second-race", &["echo 2"]).await;
    let client = reqwest::Client::new();
    let mut claimed = Vec::new();
    for expected_id in [job_1, job_2] {
        let polled = poll(&base, &seeded, Some("11")).await;
        assert_eq!(polled.status(), StatusCode::OK);
        let body = polled.json::<serde_json::Value>().await.unwrap();
        assert_eq!(body["job_id"], expected_id);
        let attempt = body["attempt"].as_i64().unwrap();
        let start = client
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{expected_id}/start",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        claimed.push((expected_id, attempt));
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut staged_paths = Vec::new();
    for (jid, attempt) in &claimed {
        let f = tmp.path().join(format!("{jid}.tar"));
        std::fs::write(&f, b"race-bytes").unwrap();
        let staged = rg_runner::api::stage_artifact(
            &client,
            &base,
            seeded.runner_id,
            rg_core::ci::ClaimedJob {
                id: *jid,
                attempt: Some(*attempt),
            },
            &seeded.runner_token,
            &f,
        )
        .await
        .unwrap();
        staged_paths.push((*jid, *attempt, staged));
    }
    let publish_one = |(jid, attempt, staged): (i64, i64, String)| {
        let client = client.clone();
        let base = base.clone();
        let token = seeded.runner_token.clone();
        let runner_id = seeded.runner_id;
        async move {
            let resp = client
                .post(format!(
                    "{base}/api/v1/runners/{runner_id}/jobs/{jid}/artifacts"
                ))
                .bearer_auth(&token)
                .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
                .json(&serde_json::json!({
                    "name": "race-bundle",
                    "file_path": staged,
                    "overwrite": false
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
            resp.json::<serde_json::Value>().await.unwrap()
        }
    };
    let (r1, r2) = tokio::join!(
        publish_one(staged_paths[0].clone()),
        publish_one(staged_paths[1].clone())
    );
    let warnings: Vec<&str> = [r1["warning"].as_str(), r2["warning"].as_str()]
        .into_iter()
        .flatten()
        .collect();
    assert!(
        !warnings.is_empty(),
        "M5: concurrent uploads of the same name must emit at least one duplicate warning: r1={r1}, r2={r2}"
    );
}

/// H2 end-to-end on HTTP runner routes: after 128 live artifacts on attempt 1,
/// a 129th publish fails 400; handing the interrupted job back retires attempt
/// 1's rows so attempt 2 starts at 0/128, publishes a fresh artifact cleanly,
/// and downstream listing sees ONLY attempt 2's artifact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn artifact_limit_128_and_retry_after_interrupt_behave_consistently_on_both_runners() {
    use rg_core::blob_storage::BlobStorage as _;

    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "m7-h2").await;
    let polled_j = job(&db, seeded.stage_id, "many-ext", &["echo ok"]).await;
    let polled = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled.status(), StatusCode::OK);
    let body = polled.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["job_id"], polled_j);
    let attempt = body["attempt"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let claimed = rg_core::ci::ClaimedJob {
        id: polled_j,
        attempt: Some(attempt),
    };
    let start = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{polled_j}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);

    // Seed 128 live artifacts published during running attempt 1.
    let future = Some(chrono::Utc::now() + chrono::Duration::days(5));
    for i in 0..rg_core::ci::MAX_ARTIFACTS_PER_JOB {
        rg_db::ops::artifact_ops::create_artifact(
            &db,
            polled_j,
            &format!("art-{i}"),
            &format!("artifacts/jobs/{polled_j}/{i}.tar"),
            10,
            None,
            future,
        )
        .await
        .unwrap();
    }

    // 129th non-empty upload is refused 400 with the 128-artifact cap.
    let tmp = tempfile::tempdir().unwrap();
    let tar_path = tmp.path().join("payload.tar");
    std::fs::write(&tar_path, b"payload-bytes").unwrap();
    let staged = rg_runner::api::stage_artifact(
        &client,
        &base,
        seeded.runner_id,
        claimed,
        &seeded.runner_token,
        &tar_path,
    )
    .await
    .unwrap();
    let over_cap = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{polled_j}/artifacts",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .json(&serde_json::json!({
            "name": "one-too-many",
            "file_path": staged,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(over_cap.status(), StatusCode::BAD_REQUEST);
    let over_body = over_cap.text().await.unwrap();
    assert!(over_body.contains("128"), "{over_body}");

    // So is one that was let through before the last place was taken, and its
    // bytes do not stay.
    let storage = rg_core::blob_storage::LocalBlobStorage::new(&repo_root);
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    let late = tmp.path().join("late.tar");
    std::fs::write(&late, b"late-bytes").unwrap();
    let refused = rg_core::artifact::publish_from_file_for_running_job(
        &db,
        &storage,
        repo_id,
        polled_j,
        attempt,
        "late",
        &late,
        10,
        None,
        future,
        &rg_core::storage_quota::StorageLimits::default(),
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .downcast_ref::<rg_core::artifact::TooManyArtifacts>()
            .is_some(),
        "{refused:#}"
    );
    let prefix =
        rg_core::blob_storage::BlobKey::from_segments(["artifacts", "jobs", &polled_j.to_string()])
            .unwrap();
    let left = storage.list(Some(&prefix)).await.unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");

    // H2: hand back `polled_j` (simulating interruption after 128 uploads);
    // attempt 2 sees 0 artifacts and can publish a fresh artifact cleanly.
    let handed = rg_db::ops::pipeline_ops::hand_back_active_job(&db, polled_j)
        .await
        .unwrap();
    assert!(matches!(handed, rg_db::ops::pipeline_ops::HandBack::Queued));
    assert_eq!(
        rg_db::ops::artifact_ops::count_by_job(&db, polled_j)
            .await
            .unwrap(),
        0
    );
    let polled2 = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled2.status(), StatusCode::OK);
    let body2 = polled2.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body2["job_id"], polled_j);
    let attempt2 = body2["attempt"].as_i64().unwrap();
    assert!(attempt2 > attempt);
    let claimed2 = rg_core::ci::ClaimedJob {
        id: polled_j,
        attempt: Some(attempt2),
    };
    let start2 = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{polled_j}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt2.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start2.status(), StatusCode::OK);
    let staged2 = rg_runner::api::stage_artifact(
        &client,
        &base,
        seeded.runner_id,
        claimed2,
        &seeded.runner_token,
        &tar_path,
    )
    .await
    .unwrap();
    let fresh = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{polled_j}/artifacts",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt2.to_string())
        .json(&serde_json::json!({
            "name": "fresh-on-retry",
            "file_path": staged2,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::CREATED);
    let live_on_polled = rg_db::ops::artifact_ops::list_by_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap();
    assert!(
        live_on_polled.iter().any(|a| a.name == "fresh-on-retry"),
        "fresh artifact must be listed"
    );
    assert!(
        !live_on_polled
            .iter()
            .any(|a| a.job_id == polled_j && a.name.starts_with("art-")),
        "H2: prior-attempt artifacts of polled_j must not be listed after retry"
    );
}

/// `retention-days: 0` + L1 short repository policy clamping: when a repository
/// policy is 2 days, both `retention-days: 0` (default) and `retention-days: 5`
/// (clamped to min(5, 2) = 2) expire in 2 days — on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retention_days_zero_and_short_repo_policy_clamp_expiry_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  pack:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok > a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: zero-days
          path: a.txt
          retention-days: 0
      - uses: actions/upload-artifact@v4
        with:
          name: clamped-days
          path: a.txt
          retention-days: 5
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        let zero = rows.iter().find(|r| r.name == "zero-days").unwrap();
        let clamped = rows.iter().find(|r| r.name == "clamped-days").unwrap();
        let z_exp = chrono::DateTime::<chrono::Utc>::from(zero.expires_at.unwrap());
        let c_exp = chrono::DateTime::<chrono::Utc>::from(clamped.expires_at.unwrap());
        assert!(
            z_exp > zero.created_at + chrono::Duration::days(20),
            "{runner}: retention-days=0 should use repository default retention (~30d), got {z_exp}"
        );
        let expected_c = clamped.created_at + chrono::Duration::days(5);
        assert!(
            c_exp >= expected_c - chrono::Duration::minutes(2)
                && c_exp <= expected_c + chrono::Duration::minutes(2),
            "{runner}: retention-days=5 out of bounds: {c_exp} vs {expected_c}"
        );
    }

    // Clamping when the repository policy (2 days) is SHORTER than retention-days (5).
    let (base, db, _repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "short-ret").await;
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    rg_db::ops::ci_retention_ops::upsert_policy(&db, None, repo_id, 2, 7, None)
        .await
        .unwrap();
    let j = job(&db, seeded.stage_id, "pack", &["echo ok"]).await;
    let polled = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled.status(), StatusCode::OK);
    let body = polled.json::<serde_json::Value>().await.unwrap();
    let attempt = body["attempt"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let claimed = rg_core::ci::ClaimedJob {
        id: j,
        attempt: Some(attempt),
    };
    let start = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{j}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let tmp = tempfile::tempdir().unwrap();
    let tar_path = tmp.path().join("a.tar");
    std::fs::write(&tar_path, b"hello").unwrap();
    for (name, days) in [("zero-short", 0), ("five-short", 5)] {
        let staged = rg_runner::api::stage_artifact(
            &client,
            &base,
            seeded.runner_id,
            claimed,
            &seeded.runner_token,
            &tar_path,
        )
        .await
        .unwrap();
        let resp = client
            .post(format!(
                "{base}/api/v1/runners/{}/jobs/{j}/artifacts",
                seeded.runner_id
            ))
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .json(&serde_json::json!({
                "name": name,
                "file_path": staged,
                "retention_days": days,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "{name}");
    }
    let rows = rg_db::ops::artifact_ops::list_by_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap();
    for name in ["zero-short", "five-short"] {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        let exp = chrono::DateTime::<chrono::Utc>::from(row.expires_at.unwrap());
        let expected = row.created_at + chrono::Duration::days(2);
        assert!(
            exp >= expected - chrono::Duration::minutes(2)
                && exp <= expected + chrono::Duration::minutes(2),
            "{name}: expected 2d clamped expiry around {expected}, got {exp}"
        );
    }
}

/// M7 on BOTH runners: 128 live artifacts + empty uploads with
/// `if-no-files-found: ignore` and `warn` succeed on both runners, while a
/// 129th non-empty upload fails on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runner_128_limit_allows_empty_ignore_and_warn_and_fails_129th_on_both_runners() {
    let mut steps = String::from("      - run: echo ok > a.txt\n");
    for i in 0..128 {
        steps.push_str(&format!(
            "      - uses: actions/upload-artifact@v4\n        with:\n          name: a-{i}\n          path: a.txt\n"
        ));
    }
    let wf_ok = format!(
        "on: push\njobs:\n  pack:\n    runs-on: ubuntu-latest\n    steps:\n{steps}      - uses: actions/upload-artifact@v4\n        with:\n          name: empty-129\n          path: missing/\n          if-no-files-found: ignore\n      - uses: actions/upload-artifact@v4\n        with:\n          name: empty-130\n          path: missing/\n          if-no-files-found: warn\n"
    );
    let wf_fail = format!(
        "on: push\njobs:\n  pack:\n    runs-on: ubuntu-latest\n    steps:\n{steps}      - uses: actions/upload-artifact@v4\n        with:\n          name: over-129\n          path: a.txt\n"
    );
    for runner in RUNNERS {
        let ran_ok = run_on(runner, &wf_ok).await;
        assert_eq!(
            ran_ok.pipeline.status, "success",
            "{runner}: {:?}",
            ran_ok.jobs
        );
        assert_eq!(ran_ok.artifacts().await.len(), 128, "{runner}");
        let log_ok = ran_ok.log("pack");
        assert_eq!(
            log_ok.matches("warning: nothing was published").count(),
            1,
            "{runner}: only empty-130 (warn) should warn:\n{log_ok}"
        );

        let ran_fail = run_on(runner, &wf_fail).await;
        assert_eq!(
            ran_fail.pipeline.status, "failed",
            "{runner}: {:?}",
            ran_fail.jobs
        );
        assert!(
            ran_fail.log("pack").contains("128"),
            "{runner}: {}",
            ran_fail.log("pack")
        );
    }
}

/// M6 on external runner: a single trailing Actions upload fails its job when
/// artifact publication hits a storage/HTTP error (matching multi-upload), while
/// a native `.plombir-git-ci.yml` job keeps its non-fatal warning policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_runner_single_actions_upload_fails_on_storage_error_while_native_ci_stays_success(
) {
    for (config_path, config_body, expected_status) in [
        (
            ".gitea/workflows/ci.yml",
            "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: mkdir -p out && echo hi > out/report.txt\n      - uses: actions/upload-artifact@v4\n        with:\n          name: report\n          path: out/report.txt\n",
            "failed",
        ),
        (
            ".plombir-git-ci.yml",
            "stages: [build]\nbuild:\n  stage: build\n  tags: [ubuntu-latest]\n  script:\n    - mkdir -p out && echo hi > out/report.txt\n  artifacts:\n    name: report\n    paths:\n      - out/report.txt\n",
            "success",
        ),
    ] {
        let (db, dir) = crate::common::setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();

        let mut state = crate::common::build_test_app_state_with(
            db.clone(),
            repo_root.clone(),
            StateOverrides {
                ci_engine: Some(std::sync::Arc::new(rg_ci::CiEngine::new())),
                ..StateOverrides::default()
            },
        );
        state.external_runners = true;
        state.allow_host_runner = false;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = rg_http::create_router_for_test(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (token, _) = register_full(&base, "m6ext", "m6ext@example.com").await;
        let client = reqwest::Client::new();
        let created = client
            .post(format!("{base}/api/v1/repos"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "name": "ci" }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .unwrap();
        let pushed = client
            .post(format!("{base}/api/v1/repos/m6ext/ci/contents/{config_path}"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "branch": "main",
                "content": config_body,
                "message": "ci",
            }))
            .send()
            .await
            .unwrap();
        assert!(pushed.status().is_success(), "{config_path}");

        // Sabotage the deletion recovery journal so artifact publication fails
        // with a storage error on the server.
        let journal = repo_root.join("_deleted/journal");
        if journal.is_dir() {
            std::fs::remove_dir_all(&journal).unwrap();
        }
        std::fs::create_dir_all(repo_root.join("_deleted")).unwrap();
        std::fs::write(&journal, b"not a directory").unwrap();

        let (registered, runner_token) = rg_db::ops::runner_ops::register_runner(
            &db,
            None,
            repo_id,
            "m6-ext-runner",
            r#"["ubuntu-latest"]"#,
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
            registered.id,
            runner_token,
            rg_runner::JobLimits::default(),
            async {
                drop(stopped.await);
            },
            std::time::Duration::from_millis(200),
        ));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let (pipeline, jobs) = loop {
            let (pipelines, _) =
                rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 10)
                    .await
                    .unwrap();
            if let Some(p) = pipelines.first() {
                if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&p.status) {
                    let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, p.id)
                        .await
                        .unwrap();
                    break (p.clone(), jobs);
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{config_path}: timed out waiting for pipeline"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        stop.send(()).ok();
        drop(agent.await);

        assert_eq!(
            pipeline.status, expected_status,
            "{config_path}: jobs={jobs:?}"
        );
        let log = jobs[0].log.clone().unwrap_or_default();
        assert!(
            log.contains("was not published"),
            "{config_path}: expected publish refusal in log:\n{log}"
        );
    }
}

/// Round 2 6e: in-step `BuiltIn::Upload` fails when exceeding `[limits].repo_quota_mb`
/// on both embedded and external runners and leaves no artifact row behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_step_upload_past_repo_quota_fails_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p small large
          echo ok > small/a.txt
          head -c 1000000 /dev/zero > large/big.bin
      - uses: actions/upload-artifact@v4
        with:
          name: small
          path: small/
      - uses: actions/upload-artifact@v4
        with:
          name: large
          path: large/
      - run: echo "should-not-$((1 + 1))"
"#;
    let limits = rg_core::storage_quota::StorageLimits {
        repo_quota_bytes: Some(512 * 1024),
        ..Default::default()
    };
    for runner in RUNNERS {
        let ran = run_within(limits, runner, &[], workflow, Started::Push).await;
        assert_eq!(ran.jobs["build"].status, "failed", "{runner}");
        let log = ran.log("build");
        assert!(
            log.contains("quota") && !log.contains("should-not-2"),
            "{runner}: expected quota failure stopping subsequent step:\n{log}"
        );
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "{runner}: only the small artifact should remain: {rows:?}"
        );
        assert_eq!(rows[0].name, "small");
    }
}

/// Round 2 6c + 6e: `GET /runners/{id}/jobs/{job_id}/artifacts*` enforces:
/// - missing `x-plombir-git-job-attempt` header → 400
/// - stale attempt → 404
/// - foreign runner → 404
/// - renamed repository → 200 (lookup by `repo_id`)
/// - deleted repository → 404
/// - canceled/settled job → 409
#[tokio::test]
async fn runner_artifact_routes_enforce_attempt_ownership_cancellation_and_repo_lifecycle() {
    use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};

    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let seeded = seed(&base, &db, "route-acl").await;
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;

    // Seed one live artifact on this pipeline.
    let producer = job(&db, seeded.stage_id, "build", &["echo ok"]).await;
    rg_db::ops::pipeline_ops::update_job_result(
        &db,
        producer,
        "success",
        Some(0),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let storage = rg_core::blob_storage::LocalBlobStorage::new(&repo_root);
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("ok.tar");
    std::fs::write(&archive, b"artifact-payload").unwrap();
    let art = rg_core::artifact::publish_from_file(
        &db,
        &storage,
        repo_id,
        producer,
        "bundle",
        &archive,
        16,
        None,
        Some(chrono::Utc::now() + chrono::Duration::days(5)),
        &Default::default(),
    )
    .await
    .unwrap();

    // Register a second (foreign) runner on the same repo.
    let (other_runner, other_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "foreign-runner",
        r#"["ubuntu-latest"]"#,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Poll and start the consumer job on the primary runner.
    let consumer = job(&db, seeded.stage_id, "consume", &["echo c"]).await;
    let polled = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled.status(), StatusCode::OK);
    let polled = polled.json::<serde_json::Value>().await.unwrap();
    assert_eq!(polled["job_id"], consumer);
    let attempt = polled["attempt"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let start = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{consumer}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);

    let list_url = format!(
        "{base}/api/v1/runners/{}/jobs/{consumer}/artifacts",
        seeded.runner_id
    );
    let dl_url = format!("{list_url}/{}", art.id);

    // 1. Missing x-plombir-git-job-attempt header → 400 on both routes.
    for url in [&list_url, &dl_url] {
        let resp = client
            .get(url)
            .bearer_auth(&seeded.runner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "missing attempt header must return 400 on {url}"
        );
    }

    // 2. Stale attempt → 404 on both routes.
    for url in [&list_url, &dl_url] {
        let resp = client
            .get(url)
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, (attempt + 99).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "stale attempt must return 404 on {url}"
        );
    }

    // 3. Foreign runner → 404 on both routes.
    for url in [
        format!(
            "{base}/api/v1/runners/{}/jobs/{consumer}/artifacts",
            other_runner.id
        ),
        format!(
            "{base}/api/v1/runners/{}/jobs/{consumer}/artifacts/{}",
            other_runner.id, art.id
        ),
    ] {
        let resp = client
            .get(&url)
            .bearer_auth(&other_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "foreign runner must return 404 on {url}"
        );
    }

    // 4. Renamed repository → still 200 on both routes (scoped by repo_id).
    let repo_row = rg_db::entities::repository::Entity::find_by_id(repo_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut active_repo = repo_row.into_active_model();
    active_repo.name = Set("route-acl-renamed".to_string());
    let repo_row = active_repo.update(&db).await.unwrap();
    for url in [&list_url, &dl_url] {
        let resp = client
            .get(url)
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "renamed repo must keep returning 200 on {url}"
        );
    }

    // 5. Soft-deleted repository → refused before serving any artifacts
    // (`authenticate_runner` rejects credentials bound to a soft-deleted repo
    // with 401; `repo_is_live` provides defense-in-depth inside the handler).
    let mut active_repo = repo_row.into_active_model();
    active_repo.deleted_at = Set(Some(chrono::Utc::now()));
    let repo_row = active_repo.update(&db).await.unwrap();
    for url in [&list_url, &dl_url] {
        let resp = client
            .get(url)
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "deleted repo must refuse runner artifact requests on {url}"
        );
    }

    // Restore repo, then cancel the consumer job → 409 on both routes.
    let mut active_repo = repo_row.into_active_model();
    active_repo.deleted_at = Set(None);
    active_repo.update(&db).await.unwrap();
    rg_db::ops::pipeline_ops::update_job_result(
        &db,
        consumer,
        "canceled",
        Some(-1),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    for url in [&list_url, &dl_url] {
        let resp = client
            .get(url)
            .bearer_auth(&seeded.runner_token)
            .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::CONFLICT,
            "canceled job must return 409 on {url}"
        );
    }
}

/// Round 2 6b + 6d + 6e:
/// - Unicode artifact name (`сборка 1.0`) end-to-end: upload → DB → download-artifact
///   → public HTTP download `Content-Disposition` (RFC 5987)
/// - `!` negation in `path:` (including `! ${{ github.workspace }}/...`)
/// - Actions default `include-hidden-files: false` excludes `.env` and `.git/` on
///   both single trailing uploads and protocol-11 uploads, while explicit
///   `include-hidden-files: true` includes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unicode_name_negated_path_and_default_hidden_exclusion_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  single_default:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p box .hidden_dir
          echo visible > box/ok.txt
          echo secret > box/.env
          echo h2 > .hidden_dir/secret
      - uses: actions/upload-artifact@v4
        with:
          name: single-no-hidden
          path: .

  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p out
          echo keep-body > out/keep.txt
          echo skip-body > out/skip.txt
          echo ws-skip > out/ws-skip.txt
          echo hidden-body > out/.env
      - uses: actions/upload-artifact@v4
        with:
          name: сборка 1.0
          path: |
            out/**
            !out/skip.txt
            ! ${{ github.workspace }}/out/ws-skip.txt
      - uses: actions/upload-artifact@v4
        with:
          name: with-hidden
          path: out/
          include-hidden-files: true

  verify:
    needs: [single_default, build]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: сборка 1.0
          path: uni
      - uses: actions/download-artifact@v4
        with:
          name: single-no-hidden
          path: single
      - uses: actions/download-artifact@v4
        with:
          name: with-hidden
          path: hid
      - run: |
          echo "uni-keep [$(cat uni/keep.txt)]"
          test ! -e uni/skip.txt
          test ! -e uni/ws-skip.txt
          test ! -e uni/.env
          echo "single-ok [$(cat single/box/ok.txt)]"
          test ! -e single/box/.env
          test ! -e single/.hidden_dir
          test ! -e single/.git
          echo "hid-env [$(cat hid/.env)]"
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let log = ran.log("verify");
        for expected in [
            "uni-keep [keep-body]",
            "single-ok [visible]",
            "hid-env [hidden-body]",
        ] {
            assert!(
                log.contains(expected),
                "{runner}: missing `{expected}` in:\n{log}"
            );
        }
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        let uni = rows
            .iter()
            .find(|row| row.name == "сборка 1.0")
            .expect("unicode artifact row");
        let resp = reqwest::Client::new()
            .get(format!("{}/api/v1/artifacts/{}/download", ran.base, uni.id))
            .bearer_auth(&ran.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{runner}");
        let disp = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            disp.contains("filename*=UTF-8''")
                && disp.contains("%D1%81%D0%B1%D0%BE%D1%80%D0%BA%D0%B0%201.0"),
            "{runner}: expected RFC 5987 UTF-8 Content-Disposition, got: {disp}"
        );
    }
}

/// Round 2 6b: native `.plombir-git-ci.yml` `artifacts:` continues to include
/// hidden files unchanged (only Actions `upload-artifact` defaults to `false`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_ci_artifacts_continue_to_include_hidden_files() {
    let (db, dir) = crate::common::setup_test_db().await;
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
    state.allow_host_runner = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (token, _) = register_full(&base, "nathid", "nathid@example.com").await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "ci" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let repo_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let native_yml = "build:\n  script:\n    - mkdir -p out && echo hi > out/.env && echo ok > out/a.txt\n  artifacts:\n    name: native-out\n    paths:\n      - out\n";
    let pushed = client
        .post(format!(
            "{base}/api/v1/repos/nathid/ci/contents/.plombir-git-ci.yml"
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "branch": "main",
            "content": native_yml,
            "message": "native ci",
        }))
        .send()
        .await
        .unwrap();
    assert!(pushed.status().is_success());

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let pipeline = loop {
        let (pipelines, _) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 10)
                .await
                .unwrap();
        if let Some(p) = pipelines.first() {
            if !rg_db::ops::pipeline_ops::is_active_pipeline_work(&p.status) {
                break p.clone();
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(pipeline.status, "success");
    let rows = rg_db::ops::artifact_ops::list_by_pipeline(&db, pipeline.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let dl = client
        .get(format!("{base}/api/v1/artifacts/{}/download", rows[0].id))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    let bytes = dl.bytes().await.unwrap();
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes));
    let paths: Vec<String> = ar
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        paths.iter().any(|p| p == "out/.env"),
        "native CI artifact must still include hidden files: {paths:?}"
    );
}

/// Round 2 #3 end-to-end: a cross-artifact symlink chain (`pivot -> ../../..`
/// + `escape -> pivot/../../../..`) fails both `merge-multiple: true` and two
/// sequential `download-artifact` steps on both runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_artifact_symlink_chain_fails_download_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  make:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p d1/a/b/c d2/a/b/c
          ln -s ../../.. d1/a/b/c/pivot
          ln -s pivot/../../../.. d2/a/b/c/escape
      - uses: actions/upload-artifact@v4
        with:
          name: art-1
          path: d1/
      - uses: actions/upload-artifact@v4
        with:
          name: art-2
          path: d2/

  merge_step:
    needs: make
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          pattern: art-*
          path: .
          merge-multiple: true

  two_steps:
    needs: make
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: art-1
          path: .
      - uses: actions/download-artifact@v4
        with:
          name: art-2
          path: .
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.jobs["make"].status, "success", "{runner}");
        assert_eq!(ran.jobs["merge_step"].status, "failed", "{runner}");
        assert_eq!(ran.jobs["two_steps"].status, "failed", "{runner}");
        assert!(
            ran.log("merge_step").contains("escape"),
            "{runner}: {}",
            ran.log("merge_step")
        );
        assert!(
            ran.log("two_steps").contains("escape"),
            "{runner}: {}",
            ran.log("two_steps")
        );
    }
}

/// card_8179ead9099d: GitHub Actions `actions/cache` examples for Cargo, Node,
/// Python, and Go (`runner.os`, `hashFiles()`, `restore-keys`, multiple caches
/// in one job, path-version isolation, empty `hashFiles` key, `actions/cache/restore`,
/// `actions/cache/save`, `lookup-only`, and `fail-on-cache-miss`) on both the
/// embedded runner and the external `plombir-git-runner`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actions_cache_cargo_node_python_go_and_multi_cache_work_on_both_runners() {
    let workflow = r#"
on: push
jobs:
  # 1. Cargo (exact card example): cold miss -> save under Linux-cargo-<hash1>.
  cargo_cold:
    runs-on: ubuntu-latest
    steps:
      - run: echo "cargo-lock-v1" > Cargo.lock
      - id: cache
        uses: actions/cache@v4
        with:
          path: target
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: ${{ runner.os }}-cargo-
      - run: |
          mkdir -p target
          echo "cargo-v1" > target/artifact.txt
          echo "cargo-cold hit=[${{ steps.cache.outputs.cache-hit }}] primary=[${{ steps.cache.outputs.cache-primary-key }}]"

  # 2. Cargo exact hit (same Cargo.lock) -> cache-hit=true, restores target/artifact.txt.
  cargo_exact:
    needs: cargo_cold
    runs-on: ubuntu-latest
    steps:
      - run: |
          rm -rf target
          echo "cargo-lock-v1" > Cargo.lock
      - id: cache
        uses: actions/cache@v4
        with:
          path: target
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: ${{ runner.os }}-cargo-
      - if: hashFiles('**/Cargo.lock') != '' && runner.os != ''
        run: echo "cargo-exact hit=[${{ steps.cache.outputs.cache-hit }}] matched=[${{ steps.cache.outputs.cache-matched-key }}] body=[$(cat target/artifact.txt)]"

  # 3. Cargo prefix fallback (Cargo.lock changed) -> restore-keys hits v1 with cache-hit=false, saves v2.
  cargo_prefix:
    needs: cargo_exact
    runs-on: ubuntu-latest
    steps:
      - run: |
          rm -rf target
          echo "cargo-lock-v2" > Cargo.lock
      - id: cache
        uses: actions/cache@v4
        with:
          path: target
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: ${{ runner.os }}-cargo-
      - run: |
          echo "cargo-prefix hit=[${{ steps.cache.outputs.cache-hit }}] body=[$(cat target/artifact.txt)]"
          echo "cargo-v2" > target/artifact.txt

  # 4. Node + Python + Go in two chained jobs (tests multiple caches in one job
  #    AND same-key / different-path version isolation!).
  ecosystems_save:
    runs-on: ubuntu-latest
    steps:
      - run: |
          echo "pkg-v1" > package-lock.json
          echo "req-v1" > requirements.txt
          echo "go-v1" > go.sum
      - id: node
        uses: actions/cache@v4
        with:
          path: ~/.npm
          key: ${{ runner.os }}-node-${{ hashFiles('**/package-lock.json') }}
          restore-keys: ${{ runner.os }}-node-
      - id: py
        uses: actions/cache@v4
        with:
          path: ~/.cache/pip
          key: ${{ runner.os }}-pip-${{ hashFiles('**/requirements.txt') }}
          restore-keys: ${{ runner.os }}-pip-
      - id: go
        uses: actions/cache@v4
        with:
          path: ~/go/pkg/mod
          key: ${{ runner.os }}-go-${{ hashFiles('**/go.sum') }}
          restore-keys: ${{ runner.os }}-go-
      - id: same_key_a
        uses: actions/cache@v4
        with:
          path: dir-a
          key: shared-key-v1
      - id: same_key_b
        uses: actions/cache@v4
        with:
          path: dir-b
          key: shared-key-v1
      - id: empty_hash
        uses: actions/cache@v4
        with:
          path: empty-hash-dir
          key: ${{ runner.os }}-nolock-${{ hashFiles('**/does-not-exist.lock') }}
      - run: |
          mkdir -p ~/.npm ~/.cache/pip ~/go/pkg/mod dir-a dir-b empty-hash-dir
          echo "npm-cached" > ~/.npm/pkg
          echo "pip-cached" > ~/.cache/pip/whl
          echo "go-cached" > ~/go/pkg/mod/mod
          echo "from-a" > dir-a/val
          echo "from-b" > dir-b/val
          echo "from-empty-hash" > empty-hash-dir/val

  ecosystems_restore:
    needs: ecosystems_save
    runs-on: ubuntu-latest
    steps:
      - run: |
          rm -rf ~/.npm ~/.cache/pip ~/go/pkg/mod dir-a dir-b dir-c empty-hash-dir
          echo "pkg-v2" > package-lock.json
          echo "req-v1" > requirements.txt
          echo "go-v2" > go.sum
      - id: node
        uses: actions/cache@v4
        with:
          path: ~/.npm
          key: ${{ runner.os }}-node-${{ hashFiles('**/package-lock.json') }}
          restore-keys: ${{ runner.os }}-node-
      - id: py
        uses: actions/cache@v4
        with:
          path: ~/.cache/pip
          key: ${{ runner.os }}-pip-${{ hashFiles('**/requirements.txt') }}
          restore-keys: ${{ runner.os }}-pip-
      - id: go
        uses: actions/cache@v4
        with:
          path: ~/go/pkg/mod
          key: ${{ runner.os }}-go-${{ hashFiles('**/go.sum') }}
          restore-keys: ${{ runner.os }}-go-
      # Same key (`shared-key-v1`) with a third path (`dir-c`) must MISS (path version isolation).
      - id: same_key_c
        uses: actions/cache/restore@v4
        with:
          path: dir-c
          key: shared-key-v1
          restore-keys: shared-key-
      - id: same_key_a
        uses: actions/cache/restore@v4
        with:
          path: dir-a
          key: shared-key-v1
      - id: same_key_b
        uses: actions/cache/restore@v4
        with:
          path: dir-b
          key: shared-key-v1
      # Lookup-only checks without unpacking into workspace.
      - id: probe
        uses: actions/cache/restore@v4
        with:
          path: empty-hash-dir
          key: ${{ runner.os }}-nolock-${{ hashFiles('**/does-not-exist.lock') }}
          lookup-only: true
      - run: |
          test ! -e dir-c/val
          test ! -e empty-hash-dir/val
          echo "eco node=${{ steps.node.outputs.cache-hit }}/$(cat ~/.npm/pkg) py=${{ steps.py.outputs.cache-hit }}/$(cat ~/.cache/pip/whl) go=${{ steps.go.outputs.cache-hit }}/$(cat ~/go/pkg/mod/mod) a=$(cat dir-a/val) b=$(cat dir-b/val) c=[${{ steps.same_key_c.outputs.cache-hit }}] probe=${{ steps.probe.outputs.cache-hit }}"

  # 5. actions/cache/restore + actions/cache/save (including save under always()).
  split_save:
    runs-on: ubuntu-latest
    steps:
      - id: r
        uses: actions/cache/restore@v4
        with:
          path: split-dir
          key: split-key-1
      - run: |
          mkdir -p split-dir
          echo "saved-in-step" > split-dir/data
      - uses: actions/cache/save@v4
        if: always() && steps.r.outputs.cache-hit != 'true'
        with:
          path: split-dir
          key: ${{ steps.r.outputs.cache-primary-key }}

  split_restore:
    needs: split_save
    runs-on: ubuntu-latest
    steps:
      - run: rm -rf split-dir
      - id: r
        uses: actions/cache/restore@v4
        with:
          path: split-dir
          key: split-key-1
          fail-on-cache-miss: true
      - run: echo "split hit=${{ steps.r.outputs.cache-hit }} body=$(cat split-dir/data)"
"#;

    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);

        let exact_log = ran.log("cargo_exact");
        assert!(
            exact_log.contains("cargo-exact hit=[true]") && exact_log.contains("body=[cargo-v1]"),
            "{runner}: cargo_exact:\n{exact_log}"
        );
        let prefix_log = ran.log("cargo_prefix");
        assert!(
            prefix_log.contains("cargo-prefix hit=[false] body=[cargo-v1]"),
            "{runner}: cargo_prefix:\n{prefix_log}"
        );
        let eco_log = ran.log("ecosystems_restore");
        assert!(
            eco_log.contains(
                "eco node=false/npm-cached py=true/pip-cached go=false/go-cached a=from-a b=from-b c=[] probe=true"
            ),
            "{runner}: ecosystems_restore:\n{eco_log}"
        );
        let split_log = ran.log("split_restore");
        assert!(
            split_log.contains("split hit=true body=saved-in-step"),
            "{runner}: split_restore:\n{split_log}"
        );

        // fail-on-cache-miss: true on a cold cache must fail the step and job.
        let fail_workflow = r#"
on: push
jobs:
  miss:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache/restore@v4
        with:
          path: never-saved
          key: never-exists-key
          fail-on-cache-miss: true
      - name: After miss
        run: echo "SHOULD_NOT_PRINT"
"#;
        let failed = run_on(runner, fail_workflow).await;
        assert_eq!(
            failed.pipeline.status, "failed",
            "{runner}: {:?}",
            failed.jobs
        );
        let miss_log = failed.log("miss");
        assert!(
            !miss_log.contains("SHOULD_NOT_PRINT") && miss_log.contains("After miss — skipped"),
            "{runner}: step after fail-on-cache-miss should be skipped:\n{miss_log}"
        );
    }
}

/// card_8179ead9099d: protocol-11 runner is refused (`426`, protocol 12) for
/// jobs using `restore-keys` / `hashFiles()`, while a single legacy
/// `actions/cache` still dispatches to a protocol-11 runner; and HTTP cache
/// restore/upload enforces scope isolation (branch, fork PR, tag, merge_group,
/// renamed default branch), cancellation (`409`), and quota accounting.
#[tokio::test]
async fn protocol_12_caches_enforce_runner_protocol_scopes_cancel_and_quota() {
    use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "p12cache").await;
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    let client = reqwest::Client::new();

    // 0. A legacy single actions/cache job (no protocol-12 actions) still dispatches to protocol 11.
    let legacy_job = job(&db, seeded.stage_id, "legacy", &["echo hi"]).await;
    change(&db, legacy_job, |row| {
        row.cache_key = Set(Some("legacy-key".into()));
        row.cache_paths = Set(Some(serde_json::json!(["target"]).to_string()));
    })
    .await;
    let legacy_claimed = poll(&base, &seeded, Some("11")).await;
    assert_eq!(legacy_claimed.status(), StatusCode::OK);
    let legacy_json = legacy_claimed.json::<serde_json::Value>().await.unwrap();
    assert_eq!(legacy_json["job_id"], legacy_job);
    change(&db, legacy_job, |row| row.status = Set("success".into())).await;

    // 1. Protocol-12 job refused to a protocol-11 runner with 426 naming protocol 12.
    let p12_job = job(&db, seeded.stage_id, "p12", &["echo hi"]).await;
    let p12_ctx = serde_json::json!({
        "actions": [{
            "after": 0,
            "uses": "actions/cache@v4",
            "condition": "success()",
            "does": {
                "cache_restore": {
                    "key": "${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}",
                    "restore_keys": ["${{ runner.os }}-cargo-"],
                    "paths": ["target"],
                    "save_on_success": true
                }
            }
        }]
    });
    rg_db::ops::pipeline_step_ops::set_job_context(&db, p12_job, &p12_ctx.to_string())
        .await
        .unwrap();

    let refused = poll(&base, &seeded, Some("11")).await;
    assert_eq!(refused.status(), StatusCode::UPGRADE_REQUIRED);
    let body = refused.text().await.unwrap();
    assert!(body.contains("protocol 12"), "{body}");

    // Protocol-12 runner claims it cleanly.
    let claimed = poll(&base, &seeded, Some("12")).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    let claimed_json = claimed.json::<serde_json::Value>().await.unwrap();
    assert_eq!(claimed_json["job_id"], p12_job);
    let attempt = claimed_json["attempt"].as_i64().unwrap();
    let start = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{p12_job}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);

    // 2. Upload versioned cache on `main`, then verify scope isolation for a
    //    fork PR (`refs/pull/7/head`), tag (`refs/tags/v1.0.0`), and `merge_group`
    //    (`refs/merge-queue/9`): each can read `main` via prefix, writes only
    //    to its own scope, and NEVER pollutes `main` or each other.
    let version = rg_core::ci::cache_paths_version(&["target".into()]);
    let put_versioned = |job_id: i64, key: &str, bytes: Vec<u8>| {
        let client = client.clone();
        let base = base.clone();
        let token = seeded.runner_token.clone();
        let version = version.clone();
        let encoded = urlencoding::encode(key).into_owned();
        async move {
            client
                .put(format!(
                    "{base}/api/v1/runners/{}/jobs/{job_id}/cache",
                    seeded.runner_id
                ))
                .bearer_auth(&token)
                .header("x-cache-key", encoded)
                .header("x-plombir-git-cache-key-encoded", "1")
                .header("x-plombir-git-cache-version", version)
                .body(bytes)
                .send()
                .await
                .unwrap()
        }
    };
    let post_restore = |job_id: i64, key: &str, restore_keys: Vec<&str>| {
        let client = client.clone();
        let base = base.clone();
        let token = seeded.runner_token.clone();
        let version = version.clone();
        let key = key.to_owned();
        let db = db.clone();
        let rks: Vec<String> = restore_keys.into_iter().map(str::to_owned).collect();
        async move {
            let attempt = rg_db::ops::pipeline_ops::get_job(&db, job_id)
                .await
                .unwrap()
                .unwrap()
                .attempt;
            client
                .post(format!(
                    "{base}/api/v1/runners/{}/jobs/{job_id}/cache/restore",
                    seeded.runner_id
                ))
                .bearer_auth(&token)
                .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
                .json(&serde_json::json!({
                    "key": key,
                    "restore_keys": rks,
                    "version": version,
                    "lookup_only": false
                }))
                .send()
                .await
                .unwrap()
        }
    };

    // Main uploads a non-ASCII key.
    let mut read_only = p12_ctx.clone();
    read_only["actions"][0]["does"]["cache_restore"]["save_on_success"] = false.into();
    rg_db::ops::pipeline_step_ops::set_job_context(&db, p12_job, &read_only.to_string())
        .await
        .unwrap();
    assert_eq!(
        put_versioned(p12_job, "readonly", b"ignored".to_vec())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    read_only["actions"][0]["does"]["cache_restore"]["save_on_success"] = true.into();
    read_only["actions"][0]["does"]["cache_restore"]["paths"] = serde_json::json!(["elsewhere"]);
    rg_db::ops::pipeline_step_ops::set_job_context(&db, p12_job, &read_only.to_string())
        .await
        .unwrap();
    assert_eq!(
        put_versioned(p12_job, "wrong-version", b"ignored".to_vec())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    rg_db::ops::pipeline_step_ops::set_job_context(&db, p12_job, &p12_ctx.to_string())
        .await
        .unwrap();
    let stale=client.post(format!("{base}/api/v1/runners/{}/jobs/{p12_job}/cache/restore",seeded.runner_id))
        .bearer_auth(&seeded.runner_token).header(rg_core::ci::JOB_ATTEMPT_HEADER,(attempt+1).to_string())
        .json(&serde_json::json!({"key":"old","restore_keys":[],"version":version,"lookup_only":true})).send().await.unwrap();
    assert_eq!(stale.status(), StatusCode::NOT_FOUND);
    let up_main = put_versioned(p12_job, "Linux-ключ-1", b"main-bytes".to_vec()).await;
    assert_eq!(up_main.status(), StatusCode::NO_CONTENT);

    // Helper to create an assigned running job on an arbitrary ref in the same repo.
    let make_ref_job = |ref_name: &'static str, name: &'static str| {
        let db = db.clone();
        let p12_ctx = p12_ctx.to_string();
        async move {
            let p = rg_db::ops::pipeline_ops::create_pipeline(
                &db,
                repo_id,
                "1111111111111111111111111111111111111111",
                ref_name,
                "push",
                None,
            )
            .await
            .unwrap();
            let s = rg_db::ops::pipeline_ops::create_stage(&db, p.id, "build", 0)
                .await
                .unwrap();
            let j = job(&db, s.id, name, &["echo ok"]).await;
            rg_db::ops::pipeline_step_ops::set_job_context(&db, j, &p12_ctx)
                .await
                .unwrap();
            change(&db, j, |row| {
                row.runner_id = Set(Some(seeded.runner_id));
                row.status = Set("running".into());
            })
            .await;
            j
        }
    };

    let pr_job = make_ref_job("refs/pull/7/head", "fork-pr").await;
    let tag_job = make_ref_job("refs/tags/v1.0.0", "tag-run").await;
    let mg_job = make_ref_job("refs/merge-queue/9", "mg-run").await;

    // Fork PR reads main's cache via prefix fallback (`restore-keys`), then saves its own.
    let pr_res = post_restore(pr_job, "Linux-ключ-2", vec!["Linux-ключ-"]).await;
    assert_eq!(pr_res.status(), StatusCode::OK);
    assert_eq!(
        pr_res.headers().get("x-plombir-git-cache-hit").unwrap(),
        "prefix"
    );
    let matched_encoded = pr_res
        .headers()
        .get("x-plombir-git-cache-matched-key")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        urlencoding::decode(matched_encoded).unwrap(),
        "Linux-ключ-1"
    );
    assert_eq!(pr_res.bytes().await.unwrap().as_ref(), b"main-bytes");

    let pr_up = put_versioned(pr_job, "Linux-ключ-99", b"fork-poison".to_vec()).await;
    assert_eq!(pr_up.status(), StatusCode::NO_CONTENT);

    // Main, tag, and merge_group MUST NOT see the fork PR's cache!
    for other_job in [p12_job, tag_job, mg_job] {
        let check = post_restore(other_job, "Linux-ключ-99", vec!["Linux-ключ-"]).await;
        assert_eq!(check.status(), StatusCode::OK);
        assert_eq!(
            check.headers().get("x-plombir-git-cache-hit").unwrap(),
            "prefix"
        );
        assert_eq!(check.bytes().await.unwrap().as_ref(), b"main-bytes");
    }

    // 2b. Renamed default branch (`main` -> `trunk`) switches fallback scope immediately.
    let preferred = post_restore(pr_job, "other", vec!["Linux-ключ-1", "Linux-ключ-9"]).await;
    assert_eq!(preferred.bytes().await.unwrap().as_ref(), b"main-bytes");
    let other_mg = make_ref_job("refs/merge-queue/9", "other-mg").await;
    let (one, two) = tokio::join!(
        put_versioned(mg_job, "race", b"one".to_vec()),
        put_versioned(other_mg, "race", b"two".to_vec())
    );
    assert_eq!(one.status(), StatusCode::NO_CONTENT);
    assert_eq!(two.status(), StatusCode::NO_CONTENT);
    let winner = post_restore(mg_job, "race", vec![])
        .await
        .bytes()
        .await
        .unwrap();
    assert!(matches!(winner.as_ref(), b"one" | b"two"));
    assert_eq!(
        put_versioned(mg_job, "race", b"new".to_vec())
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post_restore(mg_job, "race", vec![])
            .await
            .bytes()
            .await
            .unwrap(),
        winner
    );
    let repo_row = rg_db::entities::repository::Entity::find_by_id(repo_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut repo_active = repo_row.into_active_model();
    repo_active.default_branch = Set("trunk".into());
    repo_active.update(&db).await.unwrap();

    let pr2_job = make_ref_job("refs/pull/8/head", "fork-pr-after-rename").await;
    let miss_old_main = post_restore(pr2_job, "Linux-ключ-2", vec!["Linux-ключ-"]).await;
    assert_eq!(miss_old_main.status(), StatusCode::NOT_FOUND);

    let trunk_job = make_ref_job("refs/heads/trunk", "trunk-run").await;
    // Also verify a long non-ASCII key (~400 UTF-8 bytes -> ~1200 percent-encoded header bytes) succeeds.
    let long_utf8_key = format!("Linux-ключ-{}", "ж".repeat(180));
    let up_trunk = put_versioned(trunk_job, &long_utf8_key, b"trunk-bytes".to_vec()).await;
    assert_eq!(up_trunk.status(), StatusCode::NO_CONTENT);
    let hit_trunk = post_restore(pr2_job, "Linux-ключ-3", vec!["Linux-ключ-"]).await;
    assert_eq!(hit_trunk.status(), StatusCode::OK);
    let trunk_matched = urlencoding::decode(
        hit_trunk
            .headers()
            .get("x-plombir-git-cache-matched-key")
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(trunk_matched, long_utf8_key);
    assert_eq!(hit_trunk.bytes().await.unwrap().as_ref(), b"trunk-bytes");

    // 3. Versioned cache rows are counted in repository cache storage/entry totals.
    let (entry_count, total_bytes) = rg_db::ops::ci_retention_ops::repo_cache_usage(&db, repo_id)
        .await
        .unwrap();
    assert_eq!(entry_count, 4);
    assert_eq!(
        total_bytes,
        (b"main-bytes".len() + b"fork-poison".len() + b"trunk-bytes".len() + winner.len()) as i64
    );

    // 4. Canceled / settled job upload is refused with 409 and never becomes visible.
    rg_db::ops::pipeline_ops::update_job_result(
        &db,
        tag_job,
        "canceled",
        Some(-1),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        post_restore(tag_job, &long_utf8_key, vec![]).await.status(),
        StatusCode::CONFLICT
    );
    let canceled_up = put_versioned(tag_job, "Linux-canceled-1", b"half-data".to_vec()).await;
    assert_eq!(canceled_up.status(), StatusCode::CONFLICT);
    let canceled_check = post_restore(p12_job, "Linux-canceled-1", vec!["Linux-canceled-"]).await;
    assert_eq!(canceled_check.status(), StatusCode::NOT_FOUND);
}

/// card_8179ead9099d: live Docker test — Cargo `actions/cache@v4` with
/// `runner.os`, `hashFiles('**/Cargo.lock')`, `restore-keys`, and `~` path
/// inside `alpine:3.20` containers on both the embedded and external runners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a live Docker daemon with alpine:3.20"]
async fn docker_live_actions_cache_with_hash_files_and_restore_keys_in_containers() {
    let workflow = r#"
on: push
jobs:
  warm:
    runs-on: ubuntu-latest
    container:
      image: alpine:3.20
    steps:
      - run: echo "lock-v1" > Cargo.lock
      - id: c
        uses: actions/cache@v4
        with:
          path: |
            ~/.cargo/cache
            target
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: ${{ runner.os }}-cargo-
      - run: |
          mkdir -p ~/.cargo/cache target
          echo "docker-cargo-v1" > target/bin
          echo "docker-home-v1" > ~/.cargo/cache/crate
  fallback:
    needs: warm
    runs-on: ubuntu-latest
    container:
      image: alpine:3.20
    steps:
      - run: |
          rm -rf ~/.cargo/cache target
          echo "lock-v2" > Cargo.lock
      - id: c
        uses: actions/cache@v4
        with:
          path: |
            ~/.cargo/cache
            target
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: ${{ runner.os }}-cargo-
      - run: echo "docker-cache os=${{ runner.os }} hit=${{ steps.c.outputs.cache-hit }} bin=$(cat target/bin) home=$(cat ~/.cargo/cache/crate)"
"#;
    for runner in RUNNERS {
        let ran = run_within_options(
            Default::default(),
            true,
            runner,
            &[],
            workflow,
            Started::Push,
        )
        .await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let log = ran.log("fallback");
        assert!(
            log.contains("docker-cache os=Linux hit=false bin=docker-cargo-v1 home=docker-home-v1"),
            "{runner}: missing container cache output:\n{log}"
        );
    }
}

/// W28 merge intersection test: exercises all four merged branches together on
/// both the embedded and external runners:
/// 1. Composite action with `continue-on-error: true` where an inner step fails
///    and subsequent `if: always()` `actions/upload-artifact@v4` and
///    `actions/cache/save@v4` still run;
/// 2. `hashFiles('**/Cargo.lock')` inside a composite action's `if:` and
///    `actions/cache@v4` `key:`;
/// 3. `github.event.head_commit.id` in both cache `key:` and artifact `name:`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w28_cross_branch_intersections_composite_cache_artifacts_hashfiles_and_event_on_both_runners(
) {
    let comp_cleanup = r#"
name: Fail then save
runs:
  using: composite
  steps:
    - shell: sh
      run: |
        mkdir -p comp-art comp-cache
        echo "art-from-composite" > comp-art/out.txt
        echo "cache-from-composite" > comp-cache/val.txt
        exit 1
    - if: always()
      uses: actions/upload-artifact@v4
      with:
        name: comp-${{ github.event.head_commit.id }}
        path: comp-art/
    - if: always()
      uses: actions/cache/save@v4
      with:
        path: comp-cache
        key: comp-save-${{ github.event.head_commit.id }}
"#;
    let comp_hash = r#"
name: Composite hashFiles cache
runs:
  using: composite
  steps:
    - id: c
      uses: actions/cache@v4
      with:
        path: comp-target
        key: ${{ runner.os }}-comphash-${{ hashFiles('**/Cargo.lock') }}
        restore-keys: ${{ runner.os }}-comphash-
    - if: hashFiles('**/Cargo.lock') != ''
      shell: sh
      run: |
        mkdir -p comp-target
        if [ -f comp-target/built.txt ]; then
          echo "comp-hash-restored=$(cat comp-target/built.txt)"
        else
          echo "comp-v1" > comp-target/built.txt
          echo "comp-hash-cold"
        fi
"#;
    let workflow = r#"
on: push
jobs:
  producer:
    runs-on: ubuntu-latest
    steps:
      - run: echo "lock-v1" > Cargo.lock
      - id: fail_save
        uses: ./.gitea/actions/cleanup
        continue-on-error: true
      - uses: ./.gitea/actions/hashcache
      - run: echo "fail_save outcome=${{ steps.fail_save.outcome }} conclusion=${{ steps.fail_save.conclusion }}"
  consumer:
    needs: producer
    runs-on: ubuntu-latest
    steps:
      - run: |
          rm -rf comp-art comp-cache comp-target dl
          echo "lock-v2" > Cargo.lock
      - uses: actions/download-artifact@v4
        with:
          name: comp-${{ github.event.head_commit.id }}
          path: dl
      - id: r
        uses: actions/cache/restore@v4
        with:
          path: comp-cache
          key: comp-save-${{ github.event.head_commit.id }}
          fail-on-cache-miss: true
      - uses: ./.gitea/actions/hashcache
      - run: echo "consumer art=$(cat dl/out.txt) cache=$(cat comp-cache/val.txt)"
"#;
    let files = [
        (
            "/ran/ci/contents/.gitea/actions/cleanup/action.yml",
            comp_cleanup,
        ),
        (
            "/ran/ci/contents/.gitea/actions/hashcache/action.yml",
            comp_hash,
        ),
    ];
    for runner in RUNNERS {
        let ran = run_within(Default::default(), runner, &files, workflow, Started::Push).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let prod_log = ran.log("producer");
        assert!(
            prod_log.contains("fail_save outcome=failure conclusion=success"),
            "{runner}: producer outcome:\n{prod_log}"
        );
        assert!(
            prod_log.contains("comp-hash-cold"),
            "{runner}: producer hashFiles composite:\n{prod_log}"
        );
        let cons_log = ran.log("consumer");
        assert!(
            cons_log.contains("consumer art=art-from-composite cache=cache-from-composite")
                && cons_log.contains("comp-hash-restored=comp-v1"),
            "{runner}: consumer log:\n{cons_log}"
        );
    }
}

/// H1: protocol 13 refuses jobs whose runner-evaluated step or built-in action
/// condition references a new `github.event.*` field to runners below protocol
/// 13 (`426 Upgrade Required`), while jobs that only read
/// `${{ github.event.* }}` in `run:` or `env:` continue to dispatch to older
/// runners via server-supplied `CI_EVENT_*` variables.
#[tokio::test]
async fn protocol_13_event_conditions_refuse_old_runners_while_run_and_env_keep_working() {
    use sea_orm::Set;

    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "p13event").await;

    // 1. A job that only reads `${{ github.event.pull_request.title }}` in
    // `run:` and `env:` (no `github.event.*` in runner-evaluated conditions)
    // dispatches cleanly to older runners (protocol 10 and 12) with
    // `CI_EVENT_*` supplied by the server.
    let run_only_job = job(
        &db,
        seeded.stage_id,
        "run-only",
        &["echo \"${CI_EVENT_PR_TITLE}\""],
    )
    .await;
    let run_only_steps = serde_json::json!([{
        "name": "print",
        "run": "echo \"${CI_EVENT_PR_TITLE}\"",
        "env": { "TITLE": "${CI_EVENT_PR_TITLE}" },
        "continue_on_error": false,
        "secrets": []
    }]);
    let event_ctx = serde_json::json!({
        "event": {
            "action": "opened",
            "pull_request": { "title": "Fix widget", "draft": false }
        }
    });
    change(&db, run_only_job, |row| {
        row.steps = Set(Some(run_only_steps.to_string()));
    })
    .await;
    rg_db::ops::pipeline_step_ops::set_job_context(&db, run_only_job, &event_ctx.to_string())
        .await
        .unwrap();

    let claimed_old = poll(&base, &seeded, Some("10")).await;
    assert_eq!(claimed_old.status(), StatusCode::OK);
    let claimed_old_json: serde_json::Value = claimed_old.json().await.unwrap();
    assert_eq!(claimed_old_json["job_id"], run_only_job);
    assert_eq!(
        claimed_old_json["variables"]["CI_EVENT_PR_TITLE"].as_str(),
        Some("Fix widget")
    );
    change(&db, run_only_job, |row| row.status = Set("success".into())).await;

    // 2. A job with a step `if:` reading `github.event.pull_request.draft` is
    // refused to runners below protocol 13 (both protocol 10 and 12) with 426
    // naming protocol 13, and dispatched to protocol 13.
    let step_cond_job = job(&db, seeded.stage_id, "step-cond", &["echo hi"]).await;
    let step_cond_steps = serde_json::json!([{
        "name": "guarded",
        "run": "echo hi",
        "condition": "github.event.pull_request.draft == false",
        "continue_on_error": false,
        "secrets": []
    }]);
    change(&db, step_cond_job, |row| {
        row.steps = Set(Some(step_cond_steps.to_string()));
    })
    .await;
    rg_db::ops::pipeline_step_ops::set_job_context(&db, step_cond_job, &event_ctx.to_string())
        .await
        .unwrap();

    for old_proto in ["10", "12"] {
        let refused = poll(&base, &seeded, Some(old_proto)).await;
        assert_eq!(
            refused.status(),
            StatusCode::UPGRADE_REQUIRED,
            "protocol {old_proto} must be refused for step if: github.event.*"
        );
        let body = refused.text().await.unwrap();
        assert!(body.contains("protocol 13"), "{body}");
    }

    let claimed_p13 = poll(&base, &seeded, Some("13")).await;
    assert_eq!(claimed_p13.status(), StatusCode::OK);
    let claimed_p13_json: serde_json::Value = claimed_p13.json().await.unwrap();
    assert_eq!(claimed_p13_json["job_id"], step_cond_job);
    change(&db, step_cond_job, |row| row.status = Set("success".into())).await;

    // 3. A job with a built-in action `if:` reading `github.event.action` is
    // also refused to protocol 12 and accepted by protocol 13.
    let action_cond_job = job(&db, seeded.stage_id, "action-cond", &["echo hi"]).await;
    let action_ctx = serde_json::json!({
        "actions": [{
            "after": 0,
            "uses": "actions/upload-artifact@v4",
            "condition": "github.event.action == 'opened'",
            "does": {
                "upload": { "name": "out", "paths": ["dist"] }
            }
        }],
        "event": { "action": "opened" }
    });
    rg_db::ops::pipeline_step_ops::set_job_context(&db, action_cond_job, &action_ctx.to_string())
        .await
        .unwrap();

    let refused_action = poll(&base, &seeded, Some("12")).await;
    assert_eq!(refused_action.status(), StatusCode::UPGRADE_REQUIRED);
    let claimed_action = poll(&base, &seeded, Some("13")).await;
    assert_eq!(claimed_action.status(), StatusCode::OK);
    assert_eq!(
        claimed_action.json::<serde_json::Value>().await.unwrap()["job_id"],
        action_cond_job
    );
    change(&db, action_cond_job, |row| {
        row.status = Set("success".into())
    })
    .await;

    // 4. Round 2 #8: `format('{{{0}}}', github.event.action)` contains `}}`
    // inside a single-quoted literal before `github.event.action`. The protocol
    // check uses `end_of_expression`, so protocol 12 is refused with 426 and
    // protocol 13 accepts; the same `format('{{{0}}}', github.ref)` without
    // protocol-13 event fields is still dispatched to protocol 12.
    let braced_event_job = job(&db, seeded.stage_id, "braced-event-cache", &["echo hi"]).await;
    let braced_event_ctx = serde_json::json!({
        "actions": [{
            "after": 0,
            "uses": "actions/cache/restore@v4",
            "condition": "success()",
            "does": {
                "cache_restore": {
                    "key": "${{ format('{{{0}}}', github.event.action) }}",
                    "paths": ["out"],
                    "restore_keys": [],
                    "lookup_only": false
                }
            }
        }],
        "event": { "action": "opened" }
    });
    rg_db::ops::pipeline_step_ops::set_job_context(
        &db,
        braced_event_job,
        &braced_event_ctx.to_string(),
    )
    .await
    .unwrap();

    let refused_braced = poll(&base, &seeded, Some("12")).await;
    assert_eq!(
        refused_braced.status(),
        StatusCode::UPGRADE_REQUIRED,
        "format('{{{{{{0}}}}}}', github.event.action) must refuse protocol 12"
    );
    let claimed_braced = poll(&base, &seeded, Some("13")).await;
    assert_eq!(claimed_braced.status(), StatusCode::OK);
    assert_eq!(
        claimed_braced.json::<serde_json::Value>().await.unwrap()["job_id"],
        braced_event_job
    );
    change(&db, braced_event_job, |row| {
        row.status = Set("success".into())
    })
    .await;

    let braced_ref_job = job(&db, seeded.stage_id, "braced-ref-cache", &["echo hi"]).await;
    let braced_ref_ctx = serde_json::json!({
        "actions": [{
            "after": 0,
            "uses": "actions/cache/restore@v4",
            "condition": "success()",
            "does": {
                "cache_restore": {
                    "key": "${{ format('{{{0}}}', github.ref) }}",
                    "paths": ["out"],
                    "restore_keys": [],
                    "lookup_only": false
                }
            }
        }]
    });
    rg_db::ops::pipeline_step_ops::set_job_context(
        &db,
        braced_ref_job,
        &braced_ref_ctx.to_string(),
    )
    .await
    .unwrap();

    let claimed_ref_p12 = poll(&base, &seeded, Some("12")).await;
    assert_eq!(
        claimed_ref_p12.status(),
        StatusCode::OK,
        "format('{{{{{{0}}}}}}', github.ref) without new event fields must still dispatch to protocol 12"
    );
    assert_eq!(
        claimed_ref_p12.json::<serde_json::Value>().await.unwrap()["job_id"],
        braced_ref_job
    );
}

/// Round 3 H2 + M4:
/// - H2: `publish_from_file_for_running_job` on a canceled/requeued or
///   superseded-attempt job returns `JobNotRunning`, inserts no row, and
///   deletes the just-written blob from blob storage (zero orphan blobs).
/// - M4: after a job is handed back (`after_hand_back` / `start_job`), its
///   expired artifacts are purged immediately so `[limits].repo_quota_mb` is
///   freed for the next attempt to publish a full-sized artifact without 413;
///   and a cleanup failure never prevents the next attempt from starting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requeue_frees_quota_immediately_and_stale_attempt_publish_cleans_up_blob() {
    use rg_core::blob_storage::BlobStorage as _;

    let (db, dir) = crate::common::setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let quota = rg_core::storage_quota::StorageLimits {
        repo_quota_bytes: Some(1024 * 1024), // 1 MiB
        ..Default::default()
    };
    let mut state = crate::common::build_test_app_state_with(
        db.clone(),
        repo_root.clone(),
        StateOverrides {
            storage_limits: Some(quota),
            ..StateOverrides::default()
        },
    );
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = rg_http::create_router_for_test(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let seeded = seed(&base, &db, "r3-h2-m4").await;
    let repo_id = rg_db::ops::pipeline_ops::get_pipeline(&db, seeded.pipeline_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    let job_id = job(&db, seeded.stage_id, "build", &["echo ok"]).await;
    let client = reqwest::Client::new();

    // Attempt 1 polls, starts, and publishes a 700 KiB artifact (fits 1 MiB quota).
    let polled1 = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled1.status(), StatusCode::OK);
    let attempt1 = polled1.json::<serde_json::Value>().await.unwrap()["attempt"]
        .as_i64()
        .unwrap();
    let start1 = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt1.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start1.status(), StatusCode::OK);

    let big_file = dir.path().join("big1.tar");
    std::fs::write(&big_file, vec![b'A'; 700 * 1024]).unwrap();
    let staged1 = rg_runner::api::stage_artifact(
        &client,
        &base,
        seeded.runner_id,
        rg_core::ci::ClaimedJob {
            id: job_id,
            attempt: Some(attempt1),
        },
        &seeded.runner_token,
        &big_file,
    )
    .await
    .unwrap();
    rg_runner::api::publish_artifact_with_options(
        &client,
        &base,
        seeded.runner_id,
        rg_core::ci::ClaimedJob {
            id: job_id,
            attempt: Some(attempt1),
        },
        &seeded.runner_token,
        "heavy",
        &staged1,
        None,
        false,
    )
    .await
    .unwrap();
    let (_, used_after_1) = rg_db::ops::artifact_ops::repo_usage(&db, repo_id)
        .await
        .unwrap();
    assert!(used_after_1 >= 700 * 1024, "used={used_after_1}");

    // Hand job back to the queue via deregister holding attempt 1 (triggers M4
    // immediate purge of attempt 1's expired artifacts).
    let dereg = client
        .post(format!(
            "{base}/api/v1/runners/{}/deregister",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(
            rg_core::ci::HELD_JOBS_HEADER,
            format!("{job_id}/{attempt1}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(dereg.status(), StatusCode::OK);
    let (_, used_after_requeue) = rg_db::ops::artifact_ops::repo_usage(&db, repo_id)
        .await
        .unwrap();
    assert_eq!(
        used_after_requeue, 0,
        "M4: requeue must purge expired attempt-1 artifact and free quota immediately"
    );

    // H2: a late publication from attempt 1 after requeue/attempt 2 must fail
    // with JobNotRunning AND clean up its just-written blob.
    let stale_file = dir.path().join("stale.tar");
    std::fs::write(&stale_file, b"stale-attempt-bytes").unwrap();
    let storage = rg_core::blob_storage::LocalBlobStorage::new(&repo_root);
    let err = rg_core::artifact::publish_from_file_for_running_job(
        &db,
        &storage,
        repo_id,
        job_id,
        attempt1,
        "late-attempt-1",
        &stale_file,
        19,
        None,
        None,
        &quota,
    )
    .await
    .unwrap_err();
    assert!(
        err.downcast_ref::<rg_core::artifact::JobNotRunning>()
            .is_some(),
        "expected JobNotRunning, got {err:#}"
    );
    let prefix =
        rg_core::blob_storage::BlobKey::from_segments(["artifacts", "jobs", &job_id.to_string()])
            .unwrap();
    let remaining_blobs = storage.list(Some(&prefix)).await.unwrap_or_default();
    assert!(
        remaining_blobs.is_empty(),
        "H2: uncommitted blob from stale attempt must be deleted: {remaining_blobs:?}"
    );

    // Attempt 2 polls, starts, and uploads a fresh 700 KiB artifact — MUST succeed
    // under the 1 MiB quota because attempt 1's space was freed!
    let polled2 = poll(&base, &seeded, Some("11")).await;
    assert_eq!(polled2.status(), StatusCode::OK);
    let attempt2 = polled2.json::<serde_json::Value>().await.unwrap()["attempt"]
        .as_i64()
        .unwrap();
    assert_eq!(attempt2, attempt1 + 1);
    let start2 = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{job_id}/start",
            seeded.runner_id
        ))
        .bearer_auth(&seeded.runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt2.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(start2.status(), StatusCode::OK);

    let cache_dir = rg_core::ci_cache::archive_dir(&repo_root, repo_id);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let cache_hash = "a".repeat(64);
    let version = "b".repeat(64);
    let scope = "c".repeat(64);
    let meta = || rg_db::ops::ci_retention_ops::CacheKeyMeta {
        scope_hash: &scope,
        version_hash: &version,
        cache_key: "late",
    };
    let spool = || {
        let spool = rg_core::ci_cache::spool_in(&cache_dir).unwrap();
        std::fs::write(spool.path(), b"data").unwrap();
        spool.into_temp_path()
    };
    let publish = |attempt| {
        rg_core::ci_cache::publish_cache_for_job(
            &db,
            &repo_root,
            repo_id,
            &cache_hash,
            spool(),
            4,
            "digest",
            &quota,
            Some(meta()),
            Some((job_id, attempt)),
        )
    };
    let late = publish(attempt1).await.unwrap_err();
    assert!(
        late.is::<rg_db::ops::ci_retention_ops::StaleCacheAttempt>(),
        "{late:#}"
    );
    assert_eq!(std::fs::read_dir(&cache_dir).unwrap().count(), 0);
    let (entry, saved) = publish(attempt2).await.unwrap();
    assert!(saved);
    assert!(!publish(attempt2).await.unwrap().1);
    let late = publish(attempt1).await.unwrap_err();
    assert!(
        late.is::<rg_db::ops::ci_retention_ops::StaleCacheAttempt>(),
        "{late:#}"
    );
    std::fs::remove_file(entry.file_path).unwrap();
    assert!(publish(attempt2).await.unwrap().1);
    rg_db::ops::ci_retention_ops::expire_cache_scope(&db, repo_id, &scope)
        .await
        .unwrap();
    assert!(publish(attempt2).await.unwrap().1);
    assert_eq!(std::fs::read_dir(&cache_dir).unwrap().count(), 1);
    let big_file2 = dir.path().join("big2.tar");
    std::fs::write(&big_file2, vec![b'B'; 700 * 1024]).unwrap();
    let staged2 = rg_runner::api::stage_artifact(
        &client,
        &base,
        seeded.runner_id,
        rg_core::ci::ClaimedJob {
            id: job_id,
            attempt: Some(attempt2),
        },
        &seeded.runner_token,
        &big_file2,
    )
    .await
    .unwrap();
    rg_runner::api::publish_artifact_with_options(
        &client,
        &base,
        seeded.runner_id,
        rg_core::ci::ClaimedJob {
            id: job_id,
            attempt: Some(attempt2),
        },
        &seeded.runner_token,
        "heavy",
        &staged2,
        None,
        false,
    )
    .await
    .unwrap();
}

/// Round 3 H3:
/// - explicit `include-hidden-files: false` OR `true` requires protocol 11
///   (protocol-10 runner gets 426; protocol-11 runner gets 200).
/// - omitted `include-hidden-files` on a simple trailing upload still runs on
///   a protocol-10 runner, and the job log explicitly notes that runners below
///   protocol 11 still include hidden files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn include_hidden_files_explicit_requires_protocol_11_and_omitted_warns_runner_10() {
    let client = reqwest::Client::new();

    for explicit_val in ["false", "true"] {
        let wf = format!(
            "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: mkdir -p dist && echo ok > dist/a.txt\n      - uses: actions/upload-artifact@v4\n        with:\n          name: dist\n          path: dist/\n          include-hidden-files: {explicit_val}\n"
        );
        let (base, _db, runner_id, runner_token, _dir) = push_workflow_for_poll(&wf).await;
        let poll_url = format!("{base}/api/v1/runners/{runner_id}/jobs/poll?timeout=1");
        let refused = client
            .get(&poll_url)
            .bearer_auth(&runner_token)
            .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
            .send()
            .await
            .unwrap();
        assert_eq!(
            refused.status(),
            StatusCode::UPGRADE_REQUIRED,
            "H3: explicit include-hidden-files: {explicit_val} must require protocol 11"
        );
        let accepted = client
            .get(&poll_url)
            .bearer_auth(&runner_token)
            .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "11")
            .send()
            .await
            .unwrap();
        assert_eq!(
            accepted.status(),
            StatusCode::OK,
            "protocol-11 runner must accept explicit include-hidden-files: {explicit_val}"
        );
    }

    // Omitted `include-hidden-files`: protocol-10 runner takes the job, and
    // uploading its log appends the notice that hidden files are still included.
    let wf_omitted = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: mkdir -p dist && echo ok > dist/a.txt
      - uses: actions/upload-artifact@v4
        with:
          name: dist
          path: dist/
"#;
    let (base, db, runner_id, runner_token, _dir) = push_workflow_for_poll(wf_omitted).await;
    let polled = client
        .get(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/poll?timeout=1"
        ))
        .bearer_auth(&runner_token)
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
        .send()
        .await
        .unwrap();
    assert_eq!(
        polled.status(),
        StatusCode::OK,
        "omitted include-hidden-files must stay runnable on protocol-10 runner"
    );
    let body = polled.json::<serde_json::Value>().await.unwrap();
    let job_id = body["job_id"].as_i64().unwrap();
    let attempt = body["attempt"].as_i64().unwrap();
    let started = client
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/start"
        ))
        .bearer_auth(&runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let sent = client
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(&runner_token)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, attempt.to_string())
        .header("x-job-log-mode", "replace")
        .header(rg_core::ci::RUNNER_PROTOCOL_HEADER, "10")
        .body("built ok")
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);
    let log = log_of(&db, job_id).await;
    assert!(
        log.contains("actions/upload-artifact ran on a runner below protocol 11")
            && log.contains("hidden files"),
        "H3: job log for protocol-10 runner must mention hidden files:\n{log}"
    );
}

/// Round 3 H4 + M2:
/// - H4: matrix promotion with a non-legacy name (`SARIF file`) takes
///   `include-hidden-files` from the step (default `false`), never hardcoded `true`.
/// - M2: when ONLY hidden files match, the warning/error explicitly mentions
///   hidden files and hints `include-hidden-files: true`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn matrix_promoted_upload_excludes_hidden_files_and_hidden_only_warns_clearly() {
    let workflow = r#"
on: push
jobs:
  matrix_up:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        label: ["SARIF file"]
    steps:
      - run: |
          mkdir -p dist
          echo visible > dist/app.txt
          echo secret > dist/.env
      - uses: actions/upload-artifact@v4
        with:
          name: ${{ matrix.label }}
          path: dist/

  only_hidden:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p secret_dir
          echo hidden-only > secret_dir/.env
      - uses: actions/upload-artifact@v4
        with:
          name: hidden-only
          path: secret_dir/
          if-no-files-found: warn
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&ran.db, ran.pipeline.id)
            .await
            .unwrap();
        let sarif = rows
            .iter()
            .find(|r| r.name == "SARIF file")
            .expect("SARIF file row");
        let resp = reqwest::Client::new()
            .get(format!(
                "{}/api/v1/artifacts/{}/download",
                ran.base, sarif.id
            ))
            .bearer_auth(&ran.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{runner}");
        let bytes = resp.bytes().await.unwrap();
        let mut ar = tar::Archive::new(std::io::Cursor::new(bytes));
        let paths: Vec<String> = ar
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            paths.iter().any(|p| p == "dist/app.txt"),
            "{runner}: missing dist/app.txt: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.ends_with(".env")),
            "{runner}: H4: matrix-promoted upload must NOT include .env by default: {paths:?}"
        );

        let hidden_log = ran.log("only_hidden");
        assert!(
            hidden_log.contains("only hidden files")
                && hidden_log.contains("include-hidden-files: true"),
            "{runner}: M2: hidden-only upload must tell the user about hidden files:\n{hidden_log}"
        );
    }
}

#[tokio::test]
async fn cache_round_trip_between_legacy_and_versioned_actions() {
    let workflow = r#"on: push
jobs:
  prime:
    runs-on: ubuntu-latest
    steps:
      - run: mkdir out && echo simple > out/value
      - uses: actions/cache@v4
        with: {path: out, key: simple}
  move:
    needs: prime
    runs-on: ubuntu-latest
    steps:
      - run: rm -rf out
      - uses: actions/cache/restore@v4
        with: {path: out, key: simple, fail-on-cache-miss: true}
      - run: test "$(cat out/value)" = simple && echo versioned > out/value
      - uses: actions/cache/save@v4
        with: {path: out, key: second}
  read:
    needs: move
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: {path: out, key: second}
      - run: test "$(cat out/value)" = versioned && rm -rf out
  unicode:
    needs: read
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: {path: out, key: ключ}
      - run: mkdir -p out && echo utf8 > out/value
  verify:
    needs: unicode
    runs-on: ubuntu-latest
    steps:
      - id: c
        uses: actions/cache@v4
        with: {path: out, key: ключ}
      - run: test "$(cat out/value)" = utf8 && test '${{ steps.c.outputs.cache-hit }}' = true
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
    }
}

#[tokio::test]
async fn cache_runtime_conditions_outputs_and_dispatch_inputs_on_both_runners() {
    let workflow = r#"on:
  workflow_dispatch:
    inputs:
      flavor:
        type: string
        required: true
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo lock > Cargo.lock
      - id: checked
        uses: actions/checkout@v4
        if: hashFiles('Cargo.lock') != ''
      - run: test '${{ steps.checked.outcome }}' = success
      - uses: actions/cache@v4
        if: hashFiles('Cargo.lock') != '' && runner.os != ''
        with: {path: out, key: test}
      - run: mkdir out && echo data > out/value
      - uses: actions/cache/save@v4
        with:
          path: out
          key: ${{ format('{0}-{1}', runner.os, inputs.flavor) }}
      - id: restore
        uses: actions/cache/restore@v4
        with:
          path: out
          key: ${{ format('{0}-{1}', runner.os, github.event.inputs.flavor) }}
          fail-on-cache-miss: true
      - run: test '${{ steps.restore.outputs.cache-hit }}' = true
  read:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        if: runner.os == 'Linux'
        with: {path: out, key: test}
      - run: test "$(cat out/value)" = data
      - uses: actions/upload-artifact@v4
        if: hashFiles('out/value') != ''
        with: {name: result, path: out}
"#;
    for runner in RUNNERS {
        let ran = run_started_by(runner, workflow, Started::Dispatch(&[("flavor", "debug")])).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        assert!(
            ran.artifacts().await.contains("result"),
            "{runner}: {}",
            ran.log("read")
        );
    }
}

#[tokio::test]
async fn cache_first_save_wins_and_post_job_does_not_replace_it() {
    let workflow = r#"on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: {path: out, key: frozen}
      - run: mkdir out && echo first > out/value
      - uses: actions/cache/save@v4
        with: {path: out, key: frozen}
      - run: echo second > out/value
      - uses: actions/cache/save@v4
        with: {path: out, key: frozen}
  read:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache/restore@v4
        with: {path: out, key: frozen, fail-on-cache-miss: true}
      - run: test "$(cat out/value)" = first
"#;
    for runner in RUNNERS {
        let ran = run_on(runner, workflow).await;
        assert_eq!(ran.pipeline.status, "success", "{runner}: {:?}", ran.jobs);
        assert!(ran.log("build").contains("already"), "{}", ran.log("build"));
    }
}

#[tokio::test]
async fn cache_protocol_checks_step_text_and_action_conditions_before_claim() {
    use sea_orm::Set;
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "runtime-cache").await;
    for (n,(field,ctx)) in [
        (serde_json::json!({"run":"echo ${RUNNER_OS}"}),serde_json::json!({})),
        (serde_json::json!({"env":{"HERE":"${RUNNER_OS}"}}),serde_json::json!({})),
        (serde_json::json!({"working_directory":"${RUNNER_OS}"}),serde_json::json!({})),
        (serde_json::json!({}),serde_json::json!({"actions":[{"uses":"actions/checkout@v4","condition":"hashFiles('x') != ''"}]})),
    ].into_iter().enumerate(){
        let id=job(&db,seeded.stage_id,&format!("field{n}"),&["echo hi"]).await;
        change(&db,id,|row|{
            row.steps=Set(Some(serde_json::json!([field]).to_string()));
            row.job_context=Set(Some(ctx.to_string()));
        }).await;
        let old=poll(&base,&seeded,Some("11")).await;
        assert_eq!(old.status(),StatusCode::UPGRADE_REQUIRED,"field {n}");
        assert!(old.text().await.unwrap().contains("protocol 12"));
        change(&db,id,|row|row.status=Set("success".into())).await;
    }
}

#[tokio::test]
async fn cache_quota_refuses_step_and_post_job_publication_on_both_runners() {
    use rg_core::storage_quota::StorageLimits;
    let workflow = r#"on: push
jobs:
  post:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with: {key: post, path: out}
      - run: mkdir -p out && head -c 1000000 /dev/zero > out/data
  explicit:
    runs-on: ubuntu-latest
    needs: post
    steps:
      - run: mkdir -p out && head -c 1000000 /dev/zero > out/data
      - uses: actions/cache/save@v4
        with: {key: explicit, path: out}
"#;
    for limits in [
        StorageLimits {
            ci_cache_max_entries_per_repo: Some(0),
            ..Default::default()
        },
        StorageLimits {
            repo_quota_bytes: Some(512 * 1024),
            ..Default::default()
        },
    ] {
        for runner in RUNNERS {
            let ran = run_within(limits, runner, &[], workflow, Started::Push).await;
            for (name, expected) in [("post", "success"), ("explicit", "failed")] {
                assert_eq!(
                    ran.jobs[name].status,
                    expected,
                    "{runner}: {}",
                    ran.log(name)
                );
                assert!(!ran.cached(name).await);
                assert!(
                    ran.log(name).contains("not saved"),
                    "{runner}: {}",
                    ran.log(name)
                );
            }
        }
    }
}

#[tokio::test]
async fn cache_old_wire_format_maps_only_actions_to_versioned_keys() {
    use sea_orm::Set;
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "legacy-wire").await;
    let id = job(&db, seeded.stage_id, "legacy", &["echo hi"]).await;
    change(&db, id, |row| {
        row.steps = Set(Some(r#"[{"run":"echo hi"}]"#.into()));
        row.cache_key = Set(Some("ключ".into()));
        row.cache_paths = Set(Some(r#"["out"]"#.into()));
    })
    .await;
    let old = poll(&base, &seeded, Some("11")).await;
    assert_eq!(old.status(), StatusCode::UPGRADE_REQUIRED);
    change(&db, id, |row| row.cache_key = Set(Some("plain".into()))).await;
    let claimed = poll(&base, &seeded, Some("11")).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    let client = reqwest::Client::new();
    let token = &seeded.runner_token;
    let url = format!("{base}/api/v1/runners/{}/jobs/{id}", seeded.runner_id);
    let put = || {
        client
            .put(format!("{url}/cache"))
            .bearer_auth(token)
            .header("x-cache-key", "plain")
            .body("tar")
    };
    assert_eq!(put().send().await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(
        client
            .post(format!("{url}/start"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(put().send().await.unwrap().status(), StatusCode::NO_CONTENT);
    let version = rg_core::ci::cache_paths_version(&["out".into()]);
    let attempt = claimed.json::<serde_json::Value>().await.unwrap()["attempt"]
        .as_i64()
        .unwrap()
        .to_string();
    let restore = |v: &str| {
        client.post(format!("{url}/cache/restore")).bearer_auth(token)
        .json(&serde_json::json!({"key":"plain","version":v,"lookup_only":false,"restore_keys":[]}))
    };
    let missing = restore(&version).send().await.unwrap();
    let wrong = restore(&"a".repeat(64))
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt)
        .send()
        .await
        .unwrap();
    let save_only =
        serde_json::json!({"actions":[{"does":{"cache_save":{"key":"plain","paths":["out"]}}}]});
    change(&db, id, |row| {
        row.job_context = Set(Some(save_only.to_string()))
    })
    .await;
    let refused = restore(&version)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt)
        .send()
        .await
        .unwrap();
    assert_eq!(
        [missing.status(), wrong.status(), refused.status()],
        [StatusCode::BAD_REQUEST; 3]
    );
    change(&db, id, |row| row.job_context = Set(None)).await;
    let read = restore(&version)
        .header(rg_core::ci::JOB_ATTEMPT_HEADER, &attempt)
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(read.bytes().await.unwrap().as_ref(), b"tar");
    let get = || {
        client
            .get(format!("{url}/cache"))
            .bearer_auth(token)
            .header("x-cache-key", "plain")
    };
    assert_eq!(
        get().send().await.unwrap().bytes().await.unwrap().as_ref(),
        b"tar"
    );
    change(&db, id, |row| row.steps = Set(None)).await;
    assert_eq!(get().send().await.unwrap().status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cache_protocol_covers_runner_os_outside_steps() {
    use sea_orm::Set;
    use serde_json::json;
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "runtime-fields").await;
    let os = "${RUNNER_OS}";
    let mut missed = vec![];
    for (n, ctx) in [
        json!({}),
        json!({}),
        json!({}),
        json!({}),
        json!({"outputs":{"label":os}}),
        json!({"env_outputs":{"label":os}}),
        json!({"actions":[{"does":{"upload":{"name":os,"paths":["out"]}}}]}),
        json!({"actions":[{"does":{"download":{"name":"data","path":os}}}]}),
        json!({"actions":[{"does":{"cache":{"key":os,"paths":["out"]}}}]}),
        json!({"actions":[{"does":{"artifact":{"name":os,"paths":["out"]}}}]}),
        json!({"settled_actions":{"cache":["key",[os]]}}),
        json!({"settled_actions":{"artifact":[os,["out"]]}}),
        json!({"services":[{"key":"database","image":"db","env":{"OS":os}}]}),
        json!({}),
    ]
    .into_iter()
    .enumerate()
    {
        let id = job(&db, seeded.stage_id, &format!("field{n}"), &["echo hi"]).await;
        change(&db, id, |row| {
            row.steps = Set(Some(json!([{"run":"echo hi"}]).to_string()));
            row.job_context = Set(Some(ctx.to_string()));
            match n {
                0 => row.variables = Set(Some(json!({"HERE":os}).to_string())),
                1 => row.artifacts = Set(Some(json!({"name":"result","paths":[os]}).to_string())),
                2 => row.cache_key = Set(Some(os.into())),
                3 => row.cache_paths = Set(Some(json!([os]).to_string())),
                13 => row.steps = Set(Some(json!([{"name":os,"run":"true"}]).to_string())),
                _ => {}
            }
        })
        .await;
        let old = poll(&base, &seeded, Some("11")).await;
        if old.status() != StatusCode::UPGRADE_REQUIRED
            || !old.text().await.unwrap().contains("protocol 12")
        {
            missed.push(n);
        }
        change(&db, id, |row| row.status = Set("success".into())).await;
    }
    let id = job(&db, seeded.stage_id, "payload", &["echo hi"]).await;
    change(&db, id, |row| {
        row.job_context = Set(Some(json!({"event":{"title":os}}).to_string()));
    })
    .await;
    let old = poll(&base, &seeded, Some("11")).await;
    assert_eq!(old.status(), StatusCode::OK);
    assert_eq!(old.json::<serde_json::Value>().await.unwrap()["job_id"], id);
    assert!(missed.is_empty(), "fields missed: {missed:?}");
}

#[tokio::test]
async fn composite_cache_and_artifact_failures_are_absorbed_on_both_runners() {
    let files = [
        (
            "restore",
            "cache/restore",
            "path: out, key: absent, fail-on-cache-miss: true",
        ),
        ("save", "cache/save", "path: out, key: save"),
        ("download", "download-artifact", "name: absent"),
        (
            "cache",
            "cache",
            "path: out, key: cold, fail-on-cache-miss: true",
        ),
        (
            "upload",
            "upload-artifact",
            "name: absent, path: absent, if-no-files-found: error",
        ),
    ];
    let mut workflow=String::from("on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: mkdir out && echo data > out/file\n");
    let mut sources = vec![];
    for (name, action, inputs) in files {
        sources.push((format!("/ran/ci/contents/.gitea/actions/{name}/action.yml"),
            format!("name: {name}\nruns:\n  using: composite\n  steps:\n    - uses: actions/{action}@v4\n      with: {{{inputs}}}\n")));
        workflow.push_str(&format!("      - id: {name}\n        uses: ./.gitea/actions/{name}\n        continue-on-error: true\n"));
        workflow.push_str(&r#"      - run: echo "CHECK-NAME=${{ steps.NAME.outcome }}/${{ steps.NAME.conclusion }}"
"#.replace("NAME",name));
    }
    let sources: Vec<_> = sources
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    for runner in RUNNERS {
        let limits = rg_core::storage_quota::StorageLimits {
            ci_cache_max_entries_per_repo: Some(0),
            ..Default::default()
        };
        let ran = run_within(limits, runner, &sources, &workflow, Started::Push).await;
        let log = ran.log("build");
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
        let ctx: serde_json::Value =
            serde_json::from_str(ran.jobs["build"].job_context.as_deref().unwrap()).unwrap();
        let actions = ctx["actions"].as_array().unwrap();
        assert_eq!(actions.len(), files.len());
        for (name, _, _) in files {
            assert!(
                log.contains(&format!("CHECK-{name}=failure/success")),
                "{runner}: {log}"
            );
        }
        assert!(
            actions.iter().all(|a| a["continue_on_error"] == true),
            "{ctx}"
        );
    }
}

#[tokio::test]
async fn anonymous_composite_steps_are_hidden_from_outcome_filters() {
    let action = r#"name: nested
runs:
  using: composite
  steps:
    - id: sub
      shell: sh
      run: exit 1
      continue-on-error: true
"#;
    let workflow = r#"on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: ./.gitea/actions/nested
      - if: contains(steps.*.outcome, 'failure')
        run: exit 1
      - run: echo filtered
"#;
    for runner in RUNNERS {
        let ran = run_within(
            Default::default(),
            runner,
            &[("/ran/ci/contents/.gitea/actions/nested/action.yml", action)],
            workflow,
            Started::Push,
        )
        .await;
        assert_eq!(
            ran.pipeline.status,
            "success",
            "{runner}: {}",
            ran.log("build")
        );
        assert!(ran.log("build").contains("filtered"));
    }
}

#[tokio::test]
async fn cache_protocol_11_accepts_a_native_jobs_own_runner_os() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "native-os").await;
    let id = job(&db, seeded.stage_id, "native", &[]).await;
    change(&db, id, |row| {
        row.variables = sea_orm::Set(Some(r#"{"HERE":"${RUNNER_OS}","RUNNER_OS":"mine"}"#.into()));
    })
    .await;
    let claimed = poll(&base, &seeded, Some("11")).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    assert_eq!(
        claimed.json::<serde_json::Value>().await.unwrap()["job_id"],
        id
    );
}

async fn check_cache_git_warning(path: &str, count: usize) {
    let workflow = r#"on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          test -e .git || mkdir .git
          mkdir -p node_modules && echo kept > node_modules/value
      - uses: actions/cache@v4
        with: {path: PATH_HERE, key: later}
      - uses: actions/cache/save@v4
        with: {path: PATH_HERE, key: now}
"#
    .replace("PATH_HERE", path);
    for runner in RUNNERS {
        let ran = run_on(runner, &workflow).await;
        let log = ran.log("build");
        assert_eq!(ran.pipeline.status, "success", "{runner}: {log}");
        assert!(
            ran.cached("now").await && ran.cached("later").await,
            "{runner}: {log}"
        );
        assert_eq!(
            log.matches("WARNING: CI cache excludes the workspace .git")
                .count(),
            count,
            "{runner}: {log}"
        );
    }
}

#[tokio::test]
async fn cache_git_warning_is_absent_for_node_modules() {
    check_cache_git_warning("node_modules", 0).await;
}

#[tokio::test]
async fn cache_git_warning_is_once_for_the_workspace() {
    check_cache_git_warning(".", 1).await;
}
