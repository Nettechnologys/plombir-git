//! card_d2d1294d9d26: a repository, or else the server, says for how long the logs
//! of finished jobs are kept, and the pass over expired artifacts and caches deletes
//! the older ones. What is asked for a deleted log is told that it was deleted.

use rg_db::ops::pipeline_ops;
use rg_http::api::ci_retention::cleanup_expired_storage;
use sea_orm::ConnectionTrait as _;
use serde_json::{json, Value};

use crate::ci_cache_tests::create_private_repo;
use crate::common::{register_full, spawn_test_app_with_state};

struct Forge {
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    repo_id: i64,
    pipeline: i64,
    stage: i64,
    url: String,
    owner: String,
}

impl Forge {
    async fn new() -> Self {
        let (base, db, state) = spawn_test_app_with_state().await;
        let (owner, _) = register_full(&base, "owner", "owner@example.com").await;
        let repo_id = create_private_repo(&base, &owner, "app").await;
        let sha = "a".repeat(40);
        let main = "refs/heads/main";
        let pipeline = pipeline_ops::create_pipeline(&db, repo_id, &sha, main, "push", None)
            .await
            .unwrap()
            .id;
        let stage = pipeline_ops::create_stage(&db, pipeline, "build", 0)
            .await
            .unwrap()
            .id;
        Self {
            db,
            state,
            repo_id,
            pipeline,
            stage,
            url: format!("{base}/api/v1/repos/owner/app"),
            owner,
        }
    }

    /// A job in `status` with a log and a step, which finished `days` ago.
    async fn job(&self, status: &str, days: i64) -> i64 {
        self.job_in(self.stage, status, days).await
    }

    async fn job_in(&self, stage: i64, status: &str, days: i64) -> i64 {
        let job = pipeline_ops::create_job(
            &self.db, stage, "build", "true", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .unwrap()
        .id;
        pipeline_ops::append_job_log(&self.db, job, "the log")
            .await
            .unwrap();
        self.db
            .execute_unprepared(&format!(
                "UPDATE pipeline_jobs SET status = '{status}', \
                 finished_at = datetime('now', '-{days} days') WHERE id = {job}; \
                 INSERT INTO pipeline_job_steps (job_id, number, name, status, log) \
                 VALUES ({job}, 1, 'Compile', 'success', 'of the step')"
            ))
            .await
            .unwrap();
        job
    }

    async fn send(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("an answer");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }

    async fn read(&self, path: &str) -> Value {
        let (status, body) = self
            .send(&self.owner, reqwest::Method::GET, path, None)
            .await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn save(&self, days: Value) -> (u16, Value) {
        let mut policy = json!({ "artifact_retention_days": 30, "cache_retention_days": 7 });
        if days != json!("absent") {
            policy["log_retention_days"] = days;
        }
        self.send(
            &self.owner,
            reqwest::Method::PUT,
            "/actions/retention",
            Some(policy),
        )
        .await
    }

    /// Press the button.
    async fn clean(&self) -> Value {
        let path = "/actions/retention/expired";
        let (status, body) = self
            .send(&self.owner, reqwest::Method::DELETE, path, None)
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["failures"], 0, "{body}");
        body
    }

    /// An old job of a repository that has chosen nothing.
    async fn job_of_another_repository(&self) -> i64 {
        let base = self.url.split("/api/").next().unwrap();
        let repo_id = create_private_repo(base, &self.owner, "other").await;
        let sha = "b".repeat(40);
        let main = "refs/heads/main";
        let pipeline = pipeline_ops::create_pipeline(&self.db, repo_id, &sha, main, "push", None)
            .await
            .unwrap()
            .id;
        let stage = pipeline_ops::create_stage(&self.db, pipeline, "build", 0)
            .await
            .unwrap()
            .id;
        self.job_in(stage, "success", 40).await
    }

    async fn repository_of(&self, job: i64) -> Option<i64> {
        let job = pipeline_ops::get_job(&self.db, job).await.unwrap();
        job.expect("the job stays").repo_id
    }

    /// The details of the entries about `action`, the last one first, each of which is
    /// about this repository and names its owner.
    async fn audited(&self, action: &str) -> Vec<Value> {
        let (entries, _) = rg_db::ops::audit_log_ops::list_paginated(
            &self.db,
            0,
            10,
            None,
            Some(action),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        entries
            .into_iter()
            .map(|entry| {
                assert_eq!(entry.username.as_deref(), Some("owner"));
                assert_eq!(entry.resource_id, Some(self.repo_id));
                assert_eq!(entry.resource_name.as_deref(), Some("owner/app"));
                serde_json::from_str(entry.details.as_deref().expect("details")).unwrap()
            })
            .collect()
    }

    /// The log of the job, that of its step and the job as its pipeline lists it.
    async fn seen(&self, job: i64) -> [Value; 3] {
        let pipeline = format!("/pipelines/{}", self.pipeline);
        let of_job = format!("{pipeline}/jobs/{job}");
        let listed = self.read(&pipeline).await;
        let listed = listed["stages"][0]["jobs"]
            .as_array()
            .expect("the jobs")
            .iter()
            .find(|listed| listed["id"] == job)
            .expect("the job stays")
            .clone();
        [
            self.read(&format!("{of_job}/log")).await,
            self.read(&format!("{of_job}/steps/1/log")).await,
            listed,
        ]
    }

    async fn has_its_log(&self, job: i64) {
        let [log, step, listed] = self.seen(job).await;
        assert_eq!(log["content"], "the log");
        assert_eq!(step["content"], "of the step");
        assert_eq!(listed["has_log"], true);
        for answer in [log, step, listed] {
            assert!(answer.get("log_removed_at").is_none(), "{answer}");
        }
    }

    async fn log_is_deleted(&self, job: i64, status: &str) {
        let [log, step, listed] = self.seen(job).await;
        assert_eq!(
            (&log["content"], &log["total_length"]),
            (&json!(""), &json!(0))
        );
        assert_eq!(step["content"], "");
        assert_eq!(step["status"], "success");
        assert_eq!(listed["has_log"], false);
        assert_eq!(listed["status"], status);
        for answer in [&log, &step, &listed] {
            assert!(answer["log_removed_at"].is_string(), "{answer}");
        }
    }
}

#[tokio::test]
async fn logs_go_once_the_repository_says_for_how_long_they_are_kept() {
    let forge = Forge::new().await;
    let old = forge.job("failed", 91).await;
    let recent = forge.job("success", 89).await;
    let running = forge.job("running", 400).await;
    let waiting = forge.job("waiting_approval", 400).await;

    // Nobody has said anything: whatever the age, logs stay.
    let policy = forge.read("/actions/retention").await;
    assert_eq!(policy["log_retention_days"], Value::Null);
    assert_eq!(policy["default_log_retention_days"], Value::Null);
    assert_eq!(forge.clean().await["logs_deleted"], 0);
    let pass = cleanup_expired_storage(&forge.state, None).await.unwrap();
    assert_eq!(pass.logs_deleted, 0);
    forge.has_its_log(old).await;

    let (status, policy) = forge.save(json!(90)).await;
    assert_eq!((status, &policy["log_retention_days"]), (200, &json!(90)));
    assert_eq!(forge.clean().await["logs_deleted"], 1);

    forge.log_is_deleted(old, "failed").await;
    for job in [recent, running, waiting] {
        forge.has_its_log(job).await;
    }
    assert_eq!(forge.clean().await["logs_deleted"], 0);
}

#[tokio::test]
async fn whoever_administers_the_repository_chooses_within_the_limits() {
    let forge = Forge::new().await;
    for days in [json!(0), json!(-1), json!(3651)] {
        let (status, body) = forge.save(days).await;
        assert_eq!(status, 400, "{body}");
    }
    for days in [json!(1), json!(3650)] {
        let (status, policy) = forge.save(days.clone()).await;
        assert_eq!((status, &policy["log_retention_days"]), (200, &days));
    }
    // A client from before the setting leaves it, null takes it back.
    let (_, policy) = forge.save(json!("absent")).await;
    assert_eq!(policy["log_retention_days"], 3650);
    let (_, policy) = forge.save(Value::Null).await;
    assert_eq!(policy["log_retention_days"], Value::Null);

    // Somebody who may write to the repository does not administer it.
    let base = forge.url.split("/api/").next().unwrap();
    let (writer, writer_id) = register_full(base, "writer", "writer@example.com").await;
    let (status, body) = forge
        .send(
            &forge.owner,
            reqwest::Method::POST,
            "/collaborators",
            Some(json!({ "user_id": writer_id, "permission": "write" })),
        )
        .await;
    assert!((200..300).contains(&status), "{body}");
    let policy = json!({
        "artifact_retention_days": 30, "cache_retention_days": 7, "log_retention_days": 1
    });
    for (method, path, body) in [
        (reqwest::Method::GET, "/actions/retention", None),
        (reqwest::Method::PUT, "/actions/retention", Some(policy)),
        (reqwest::Method::DELETE, "/actions/retention/expired", None),
    ] {
        let (status, answer) = forge.send(&writer, method, path, body).await;
        assert_eq!(status, 403, "{path}: {answer}");
    }
    let policy = forge.read("/actions/retention").await;
    assert_eq!(policy["log_retention_days"], Value::Null);
}

/// The setting of the server is for the repositories that have none of their own,
/// and the pass that nobody asked for goes through all of them.
#[tokio::test]
async fn the_server_says_it_for_the_repositories_that_do_not() {
    let forge = Forge::new().await;
    let old = forge.job("success", 40).await;
    let recent = forge.job("success", 20).await;
    let mut state = forge.state.clone();
    state.storage_limits.ci_log_retention_days = Some(30);

    // Longer than the server keeps them.
    forge.save(json!(60)).await;
    let pass = cleanup_expired_storage(&state, None).await.unwrap();
    assert_eq!((pass.logs_deleted, pass.failures), (0, 0));
    forge.has_its_log(old).await;

    forge.save(Value::Null).await;
    // As a job that had finished before its repository was written down with it.
    forge
        .db
        .execute_unprepared("UPDATE pipeline_jobs SET repo_id = NULL")
        .await
        .unwrap();
    let pass = cleanup_expired_storage(&state, None).await.unwrap();
    assert_eq!((pass.logs_deleted, pass.failures), (1, 0));
    forge.log_is_deleted(old, "success").await;
    forge.has_its_log(recent).await;

    // Shorter than the server, and only for this repository.
    forge.save(json!(10)).await;
    let elsewhere = cleanup_expired_storage(&state, Some(forge.repo_id + 1)).await;
    assert_eq!(elsewhere.unwrap().logs_deleted, 0);
    let pass = cleanup_expired_storage(&state, Some(forge.repo_id)).await;
    assert_eq!(pass.unwrap().logs_deleted, 1);
    forge.log_is_deleted(recent, "success").await;

    // What the page of the settings says about the server.
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/api/v1/repos/owner/app/actions/retention",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let policy = reqwest::Client::new()
        .get(url)
        .bearer_auth(&forge.owner)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(policy["log_retention_days"], 10);
    assert_eq!(policy["default_log_retention_days"], 30);
}

/// What finished before `pipeline_jobs` had a repository is found by the button as well,
/// whether or not a pass over the whole server has been there. The jobs of the
/// repositories nobody has said anything about are left alone.
#[tokio::test]
async fn the_button_finds_the_jobs_from_before_they_named_their_repository() {
    let forge = Forge::new().await;
    let old = forge.job("success", 40).await;
    let elsewhere = forge.job_of_another_repository().await;
    let forget = "UPDATE pipeline_jobs SET repo_id = NULL";
    forge.db.execute_unprepared(forget).await.unwrap();
    forge.save(json!(30)).await;

    assert_eq!(forge.clean().await["logs_deleted"], 1);
    forge.log_is_deleted(old, "success").await;
    assert_eq!(forge.repository_of(elsewhere).await, None);

    // Nor does the pass of a server that says nothing itself look at them.
    let another = forge.job("success", 40).await;
    forge.db.execute_unprepared(forget).await.unwrap();
    let pass = cleanup_expired_storage(&forge.state, None).await.unwrap();
    assert_eq!((pass.logs_deleted, pass.failures), (1, 0));
    forge.log_is_deleted(another, "success").await;
    assert_eq!(forge.repository_of(elsewhere).await, None);
}

/// Who shortened the time, from what to what, and who had the old logs deleted.
#[tokio::test]
async fn the_setting_and_the_button_are_in_the_audit_log() {
    let forge = Forge::new().await;
    forge.job("success", 40).await;
    assert_eq!(forge.save(json!(0)).await.0, 400);
    forge.save(json!(90)).await;
    forge.save(json!(30)).await;
    forge.clean().await;

    let days = |logs: Value| {
        json!({
            "artifact_retention_days": 30, "cache_retention_days": 7, "log_retention_days": logs
        })
    };
    let said = forge.audited("repo.set_ci_retention").await;
    assert_eq!(
        said,
        [
            json!({ "from": days(json!(90)), "to": days(json!(30)) }),
            json!({ "from": days(Value::Null), "to": days(json!(90)) }),
        ]
    );
    let said = forge.audited("repo.clean_ci_storage").await;
    assert_eq!(said.len(), 1);
    assert_eq!(said[0]["logs_deleted"], 1);
    assert_eq!(said[0]["failures"], 0);
    assert!(said[0].get("failed").is_none(), "{}", said[0]);
}

/// A pass that fails half way is in the audit log with what it had deleted by then.
#[tokio::test]
async fn a_button_that_failed_says_what_it_had_deleted() {
    let forge = Forge::new().await;
    let gone = "/nowhere/archive.tar";
    rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
        &forge.db,
        forge.repo_id,
        "key",
        None,
        gone,
        1,
        None,
        -1,
        None,
        None,
    )
    .await
    .unwrap();
    // What the pass reads after the caches.
    let outage = "ALTER TABLE oci_upload RENAME TO oci_upload_out_of_order";
    forge.db.execute_unprepared(outage).await.unwrap();

    let path = "/actions/retention/expired";
    let (status, _) = forge
        .send(&forge.owner, reqwest::Method::DELETE, path, None)
        .await;

    assert_eq!(status, 500);
    let said = forge.audited("repo.clean_ci_storage").await;
    assert_eq!(said.len(), 1);
    assert_eq!(said[0]["failed"], true);
    assert_eq!(said[0]["caches_deleted"], 1, "{}", said[0]);
}

/// A server that is told to stop does not go through all the old logs first.
#[tokio::test]
async fn a_server_that_stops_leaves_the_rest_to_the_next_pass() {
    let forge = Forge::new().await;
    let old = forge.job("success", 40).await;
    forge.save(json!(30)).await;
    let mut stopping = forge.state.clone();
    stopping.stopping = Default::default();
    stopping.stopping.cancel();

    let pass = cleanup_expired_storage(&stopping, None).await.unwrap();
    assert_eq!((pass.logs_deleted, pass.failures), (0, 0));
    forge.has_its_log(old).await;

    let pass = cleanup_expired_storage(&forge.state, None).await.unwrap();
    assert_eq!((pass.logs_deleted, pass.failures), (1, 0));
}

/// One log that cannot be deleted is counted, keeps none of the others, and does not
/// keep the pass going round.
#[tokio::test]
async fn a_log_that_cannot_be_deleted_is_counted_and_passed_over() {
    let forge = Forge::new().await;
    let (stuck, other) = (
        forge.job("success", 41).await,
        forge.job("success", 40).await,
    );
    forge.save(json!(30)).await;
    forge
        .db
        .execute_unprepared(&format!(
            "CREATE TRIGGER outage BEFORE DELETE ON job_log_chunks WHEN old.job_id = {stuck} \
             BEGIN SELECT RAISE(ABORT, 'out of order'); END"
        ))
        .await
        .unwrap();

    let pass = cleanup_expired_storage(&forge.state, None).await.unwrap();

    assert_eq!((pass.logs_deleted, pass.failures), (1, 1));
    forge.has_its_log(stuck).await;
    forge.log_is_deleted(other, "success").await;
}
