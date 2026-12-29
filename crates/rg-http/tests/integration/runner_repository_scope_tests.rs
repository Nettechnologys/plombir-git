//! Repository isolation for runner bearer tokens (card_174154b4ee6c).
//!
//! A runner token used to identify only a machine. The scheduler searched every
//! pending job on the instance and the poll response then decrypted the chosen
//! repository's secrets. Matching labels were therefore enough for a runner
//! registered by one repository to receive another private repository's job and
//! credentials.
//!
//! This drives the public registration and poll routes against two repositories
//! with identical labels. The foreign job is deliberately older, so removing
//! the repository predicate makes the first poll fail on the wrong job and the
//! wrong secret instead of leaving a vacuous all-denied test.

use axum::http::StatusCode;
use futures::StreamExt;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DbBackend, Statement};

use crate::common::ws::handshake_request;
use crate::common::{create_repo, register_full, spawn_test_app_with_db};

async fn put_secret(base: &str, owner_token: &str, repo: &str, name: &str, value: &str) {
    let response = reqwest::Client::new()
        .put(format!(
            "{base}/api/v1/repos/scope-owner/{repo}/actions/secrets/{name}"
        ))
        .bearer_auth(owner_token)
        .json(&serde_json::json!({ "value": value }))
        .send()
        .await
        .expect("write repository secret");
    assert_eq!(response.status(), StatusCode::CREATED);
}

async fn pending_job(db: &rg_db::DatabaseConnection, repo_id: i64, suffix: &str) -> i64 {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        &format!("{suffix:0>40}"),
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
        .await
        .expect("create stage");
    rg_db::ops::pipeline_ops::create_job(
        db,
        stage.id,
        "same-labels",
        "echo scoped",
        None,
        None,
        None,
        None,
        Some(r#"["linux"]"#),
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create pending job")
    .id
}

async fn register_runner(
    base: &str,
    admin_token: &str,
    repository: &str,
    name: &str,
) -> (i64, String) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/runners/register"))
        .bearer_auth(admin_token)
        .json(&serde_json::json!({
            "repository": repository,
            "name": name,
            "labels": ["linux"]
        }))
        .send()
        .await
        .expect("register repository runner");
    let status = response.status();
    let body = response
        .json::<serde_json::Value>()
        .await
        .expect("registration response is JSON");
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["repository"], repository);
    (
        body["id"].as_i64().expect("runner id"),
        body["token"].as_str().expect("runner token").to_owned(),
    )
}

async fn poll(base: &str, runner_id: i64, runner_token: &str, timeout: u8) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/poll?timeout={timeout}"
        ))
        .bearer_auth(runner_token)
        .send()
        .await
        .expect("poll runner job")
}

#[tokio::test]
async fn deleting_personal_and_organization_repositories_revokes_runner_tokens() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "runner-retire", "runner-retire@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .unwrap()
        .unwrap();
    let personal_id = create_repo(&base, &owner_token, "personal").await;

    let client = reqwest::Client::new();
    let org = client
        .post(format!("{base}/api/v1/orgs"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"name": "runner-retire-org"}))
        .send()
        .await
        .unwrap();
    assert_eq!(org.status(), StatusCode::CREATED);
    let org_repo = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"org": "runner-retire-org", "name": "project"}))
        .send()
        .await
        .unwrap();
    assert_eq!(org_repo.status(), StatusCode::CREATED);
    let org_repo_id = org_repo.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    for (repository, repo_id) in [
        ("runner-retire/personal", personal_id),
        ("runner-retire-org/project", org_repo_id),
    ] {
        let (runner_id, runner_token) =
            register_runner(&base, &owner_token, repository, "retired-runner").await;
        assert_eq!(
            client
                .post(format!("{base}/api/v1/runners/{runner_id}/heartbeat"))
                .bearer_auth(&runner_token)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let deleted = client
            .delete(format!("{base}/api/v1/repos/{repository}"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK, "{repository}");
        assert!(rg_db::ops::runner_ops::find_by_id(&db, runner_id)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            client
                .post(format!("{base}/api/v1/runners/{runner_id}/heartbeat"))
                .bearer_auth(&runner_token)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            poll(&base, runner_id, &runner_token, 0).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(rg_db::ops::runner_ops::register_runner(
            &db,
            None,
            repo_id,
            "late-runner",
            "[]",
            None,
            None,
            None,
        )
        .await
        .is_err());
    }

    // A database upgraded after an older soft-delete may already contain an
    // orphaned runner. Authentication must refuse that historical credential.
    let now = chrono::Utc::now();
    let old_token = "historical-orphan-token";
    let orphan = rg_db::entities::runner::ActiveModel {
        repo_id: Set(Some(personal_id)),
        name: Set("historical-orphan".to_string()),
        token_hash: Set(rg_db::token_digest(old_token)),
        status: Set("online".to_string()),
        labels: Set("[]".to_string()),
        last_seen_at: Set(now),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    assert_eq!(
        client
            .post(format!("{base}/api/v1/runners/{}/heartbeat", orphan.id))
            .bearer_auth(old_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn failed_runner_retirement_rolls_back_repository_and_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "runner-rollback", "runner-rollback@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .unwrap()
        .unwrap();
    let repo_id = create_repo(&base, &owner_token, "project").await;
    let (runner_id, runner_token) = register_runner(
        &base,
        &owner_token,
        "runner-rollback/project",
        "rollback-runner",
    )
    .await;
    let job_id = pending_job(&db, repo_id, "rollback").await;
    let started_id = pending_job(&db, repo_id, "rollback-started").await;
    for job_id in [job_id, started_id] {
        assert!(rg_db::ops::pipeline_ops::assign_job(&db, job_id, runner_id)
            .await
            .unwrap());
    }
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, started_id, None)
            .await
            .unwrap()
    );
    let status_of = |job_id| {
        let db = db.clone();
        async move {
            rg_db::ops::pipeline_ops::get_job(&db, job_id)
                .await
                .unwrap()
                .unwrap()
                .status
        }
    };

    // Fail after the repo UPDATE and job reset, just before the runner DELETE.
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!(
            "CREATE TRIGGER refuse_retirement BEFORE DELETE ON runners \
             WHEN OLD.id = {runner_id} BEGIN SELECT RAISE(ABORT, 'runner delete refused'); END"
        ),
    ))
    .await
    .unwrap();
    assert!(rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
        &db,
        repo_id,
        chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .is_err());
    assert!(rg_db::ops::repo_ops::find_by_id(&db, repo_id)
        .await
        .unwrap()
        .is_some());
    assert!(rg_db::ops::runner_ops::find_by_token(&db, &runner_token)
        .await
        .unwrap()
        .is_some());
    let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "assigned");
    assert_eq!(job.runner_id, Some(runner_id));
    assert_eq!(status_of(started_id).await, "running");

    db.execute_unprepared("DROP TRIGGER refuse_retirement")
        .await
        .unwrap();
    assert_eq!(
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
            &db,
            repo_id,
            chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .unwrap(),
        rg_db::ops::repo_ops::RepositoryRetirement::Deleted
    );
    let released = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(released.status, "pending");
    assert_eq!(released.runner_id, None);
    assert_eq!(status_of(started_id).await, "failed");
    assert!(rg_db::ops::runner_ops::find_by_id(&db, runner_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn runner_can_only_receive_jobs_and_secrets_from_its_repository() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "scope-owner", "scope-owner@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .expect("promote runner registrar")
        .expect("runner registrar exists");

    let repo_a = create_repo(&base, &owner_token, "runner-scope-a").await;
    let repo_b = create_repo(&base, &owner_token, "runner-scope-b").await;
    put_secret(
        &base,
        &owner_token,
        "runner-scope-a",
        "SHARED_SECRET",
        "only-repository-a",
    )
    .await;
    put_secret(
        &base,
        &owner_token,
        "runner-scope-b",
        "SHARED_SECRET",
        "only-repository-b",
    )
    .await;
    put_secret(
        &base,
        &owner_token,
        "runner-scope-b",
        "B_ONLY_SECRET",
        "must-not-cross",
    )
    .await;

    let (runner_a, token_a) = register_runner(
        &base,
        &owner_token,
        "scope-owner/runner-scope-a",
        "runner-a",
    )
    .await;
    let (runner_b, token_b) = register_runner(
        &base,
        &owner_token,
        "scope-owner/runner-scope-b",
        "runner-b",
    )
    .await;

    // The foreign job has the lower id. Without the repository predicate it is
    // the first matching-label job and leaks repository B's secrets to runner A.
    let job_b = pending_job(&db, repo_b, "b").await;
    let job_a = pending_job(&db, repo_a, "a").await;
    assert!(job_b < job_a, "foreign job must be considered first");

    let response_a = poll(&base, runner_a, &token_a, 30).await;
    let status_a = response_a.status();
    let body_a = response_a
        .json::<serde_json::Value>()
        .await
        .expect("runner A poll body");
    assert_eq!(status_a, StatusCode::OK, "{body_a}");
    assert_eq!(body_a["job_id"], job_a);
    assert_eq!(body_a["variables"]["SHARED_SECRET"], "only-repository-a");
    assert!(
        body_a["variables"].get("B_ONLY_SECRET").is_none(),
        "runner A received repository B's secret: {body_a}"
    );

    let no_foreign_job = poll(&base, runner_a, &token_a, 1).await;
    assert_eq!(
        no_foreign_job.status(),
        StatusCode::NO_CONTENT,
        "runner A must not receive repository B's still-pending job"
    );
    let persisted_b = rg_db::ops::pipeline_ops::get_job(&db, job_b)
        .await
        .expect("read repository B job")
        .expect("repository B job exists");
    assert_eq!(persisted_b.status, "pending");
    assert_eq!(persisted_b.runner_id, None);

    let response_b = poll(&base, runner_b, &token_b, 30).await;
    let status_b = response_b.status();
    let body_b = response_b
        .json::<serde_json::Value>()
        .await
        .expect("runner B poll body");
    assert_eq!(status_b, StatusCode::OK, "{body_b}");
    assert_eq!(body_b["job_id"], job_b);
    assert_eq!(body_b["variables"]["SHARED_SECRET"], "only-repository-b");
    assert_eq!(body_b["variables"]["B_ONLY_SECRET"], "must-not-cross");
}

#[tokio::test]
async fn rotated_secret_is_masked_from_stored_and_streamed_runner_logs() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "scope-owner", "rotation-owner@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .expect("promote runner registrar")
        .expect("runner registrar exists");
    let repo_id = create_repo(&base, &owner_token, "rotation-repo").await;
    let old = "old-rotation-secret-value";
    let new = "new-rotation-secret-value";
    put_secret(&base, &owner_token, "rotation-repo", "ROTATING", old).await;
    let (runner_id, runner_token) = register_runner(
        &base,
        &owner_token,
        "scope-owner/rotation-repo",
        "rotation-runner",
    )
    .await;
    let job_id = pending_job(&db, repo_id, "rotation").await;

    let response = poll(&base, runner_id, &runner_token, 30).await;
    assert_eq!(response.status(), StatusCode::OK);
    let issued = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(issued["variables"]["ROTATING"], old);
    let claimed = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    let sealed = claimed
        .mask_secrets_encrypted
        .expect("claim and sealed mask must be one write");
    assert!(
        !sealed.contains(old),
        "the database must not hold plaintext"
    );
    let key = rg_core::auth::encryption::derive_key(crate::common::TEST_ENCRYPTION_KEY);
    let snapshot = rg_core::auth::encryption::decrypt(&sealed, &key).unwrap();
    assert!(
        snapshot.contains(old),
        "snapshot must contain the issued value"
    );

    put_secret(&base, &owner_token, "rotation-repo", "ROTATING", new).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(handshake_request(
        &base,
        &format!("/api/v1/ws/job/{job_id}"),
        Some(&owner_token),
    ))
    .await
    .expect("owner opens job log socket");
    let welcome = socket.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(welcome.contains("connected"));

    let upload = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(&runner_token)
        .header("x-job-log-mode", "replace")
        .body(format!("old={old} new={new}"))
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), StatusCode::OK);
    let stored = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap()
        .log
        .unwrap();
    assert_eq!(stored, "old=*** new=***");

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await
        .expect("streamed log event")
        .expect("socket stays open")
        .expect("valid socket event")
        .into_text()
        .expect("text event");
    let event: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(event["event_type"], "job_log");
    assert_eq!(event["data"]["log"], "old=*** new=***");

    let finish = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/finish"
        ))
        .bearer_auth(&runner_token)
        .json(&serde_json::json!({"status": "success", "exit_code": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(finish.status(), StatusCode::OK);
    assert!(
        rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap()
            .mask_secrets_encrypted
            .is_none(),
        "a confirmed finish retires the encrypted snapshot"
    );
    socket.close(None).await.unwrap();
}

/// card_87f5f7b8ea29: a poll is a GET that claims a job. In maintenance mode it
/// went through as a read, while the `start` and `finish` that follow it are
/// refused as writes — so a runner took a job, ran it, could not report it, and
/// the job was handed out and run again. No job is handed out now.
#[tokio::test]
async fn maintenance_mode_hands_no_job_to_a_runner() {
    use crate::maintenance_mode_tests::set_maintenance;

    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "scope-owner", "scope-owner@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .expect("promote runner registrar")
        .expect("runner registrar exists");
    let repo_id = create_repo(&base, &owner_token, "maintenance-runner").await;
    let (runner_id, token) = register_runner(
        &base,
        &owner_token,
        "scope-owner/maintenance-runner",
        "maintenance-runner",
    )
    .await;
    let job_id = pending_job(&db, repo_id, "a").await;
    let status_of_job = || async {
        rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .expect("read the job")
            .expect("the job exists")
            .status
    };

    assert_eq!(
        set_maintenance(&base, &owner_token, true).await.status(),
        StatusCode::OK
    );
    let refused = poll(&base, runner_id, &token, 30).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status_of_job().await, "pending", "the poll claimed the job");

    assert_eq!(
        set_maintenance(&base, &owner_token, false).await.status(),
        StatusCode::OK
    );
    let served = poll(&base, runner_id, &token, 30).await;
    assert_eq!(served.status(), StatusCode::OK);
    let served: serde_json::Value = served.json().await.expect("the job is JSON");
    assert_eq!(served["job_id"], job_id);
}

/// card_b0a248453533: a job taken before maintenance mode is finished in it. Its
/// reports were refused as writes, so the result was lost, the watchdog put the
/// job back in the queue and it ran a second time. The reports and the artifact
/// of the job a runner holds pass now, and nothing else a runner sends does.
#[tokio::test]
async fn maintenance_mode_takes_the_reports_of_a_job_already_handed_out() {
    use crate::maintenance_mode_tests::set_maintenance;

    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "scope-owner", "scope-owner@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .expect("promote runner registrar")
        .expect("runner registrar exists");
    let repo_id = create_repo(&base, &owner_token, "maintenance-held").await;
    let repository = "scope-owner/maintenance-held";
    let (runner_id, token) = register_runner(&base, &owner_token, repository, "holder").await;
    let (other_id, other_token) = register_runner(&base, &owner_token, repository, "other").await;
    let job_id = pending_job(&db, repo_id, "a").await;
    let taken = poll(&base, runner_id, &token, 30).await;
    assert_eq!(taken.status(), StatusCode::OK);
    let waiting_id = pending_job(&db, repo_id, "b").await;
    assert_eq!(
        set_maintenance(&base, &owner_token, true).await.status(),
        StatusCode::OK
    );

    let client = reqwest::Client::new();
    let send = |method: reqwest::Method, runner: i64, bearer: &str, path: &str, body: &str| {
        let request = client
            .request(method, format!("{base}/api/v1/runners/{runner}{path}"))
            .bearer_auth(bearer)
            .header("content-type", "application/json")
            .header("x-job-log-mode", "replace")
            .body(body.to_string());
        async move { request.send().await.expect("runner request").status() }
    };
    let post = reqwest::Method::POST;
    let put = reqwest::Method::PUT;
    let job = format!("/jobs/{job_id}");
    let finished = r#"{"status":"success","exit_code":0}"#;

    // Another runner's report about this job is refused by its handler, and so
    // is its artifact.
    assert_eq!(
        send(
            put.clone(),
            other_id,
            &other_token,
            &format!("{job}/artifacts/staging"),
            "not its job"
        )
        .await,
        StatusCode::NOT_FOUND
    );
    for path in ["start", "finish"] {
        assert_eq!(
            send(
                post.clone(),
                other_id,
                &other_token,
                &format!("{job}/{path}"),
                finished
            )
            .await,
            StatusCode::NOT_FOUND,
            "{path} of a job this runner does not hold"
        );
    }

    assert_eq!(
        send(post.clone(), runner_id, &token, "/heartbeat", "").await,
        StatusCode::OK
    );
    assert_eq!(
        send(post.clone(), runner_id, &token, &format!("{job}/start"), "").await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            post.clone(),
            runner_id,
            &token,
            &format!("{job}/log"),
            "ran during maintenance"
        )
        .await,
        StatusCode::OK
    );
    // The job has no steps, so the handler answers; maintenance does not.
    assert_eq!(
        send(
            post.clone(),
            runner_id,
            &token,
            &format!("{job}/steps/1"),
            r#"{"status":"running"}"#
        )
        .await,
        StatusCode::CONFLICT
    );

    // A job that succeeded keeps what it built.
    let staged = client
        .put(format!(
            "{base}/api/v1/runners/{runner_id}{job}/artifacts/staging"
        ))
        .bearer_auth(&token)
        .header("content-type", "application/x-tar")
        .body("built during maintenance")
        .send()
        .await
        .expect("stage the artifact");
    assert_eq!(staged.status(), StatusCode::CREATED);
    let staged: serde_json::Value = staged.json().await.expect("staging answer");
    assert_eq!(
        send(
            post.clone(),
            runner_id,
            &token,
            &format!("{job}/artifacts"),
            &serde_json::json!({ "name": "build", "file_path": staged["file_path"] }).to_string()
        )
        .await,
        StatusCode::CREATED
    );

    for (method, path) in [
        (put, format!("{job}/cache?key=k")),
        (post.clone(), "/deregister".to_string()),
        (reqwest::Method::GET, "/jobs/poll?timeout=1".to_string()),
    ] {
        assert_eq!(
            send(method, runner_id, &token, &path, "{}").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path} must stay closed"
        );
    }

    assert_eq!(
        send(post, runner_id, &token, &format!("{job}/finish"), finished).await,
        StatusCode::OK
    );
    let status_of = |id: i64| {
        let db = db.clone();
        async move {
            rg_db::ops::pipeline_ops::get_job(&db, id)
                .await
                .expect("read the job")
                .expect("the job exists")
                .status
        }
    };
    assert_eq!(status_of(job_id).await, "success");
    assert_eq!(status_of(waiting_id).await, "pending");
}
