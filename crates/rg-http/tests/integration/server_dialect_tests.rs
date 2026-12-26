//! What a user gets from the API when the database is not SQLite.
//!
//! The statements behind these answers were refused by one server backend and
//! accepted by the others, so the feature was dead on that backend alone while
//! every test, on SQLite, was green. Each scenario runs on SQLite with the
//! ordinary suite and on `PLOMBIR_GIT_TEST_DATABASE_URL` in the PostgreSQL and
//! MySQL smoke jobs.

use rg_db::ops::pipeline_ops;

use crate::common::{register_full, spawn_test_app_with_db, StateOverrides};

async fn api(
    method: reqwest::Method,
    url: String,
    token: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut request = reqwest::Client::new()
        .request(method, url)
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::json!(text)),
    )
}

/// The app over the disposable server database, and the directory its
/// repositories live in.
async fn server_app() -> (String, rg_db::DatabaseConnection, tempfile::TempDir) {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to disposable server database");
    rg_db::run_migrations(&db)
        .await
        .expect("migrate disposable server database");
    let dir = tempfile::tempdir().unwrap();
    let base = crate::common::spawn_test_app_over_db_with(
        db.clone(),
        dir.path().join("repos"),
        StateOverrides::default(),
    )
    .await;
    (base, db, dir)
}

/// A server database outlives one run, so its names carry a suffix.
fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

async fn create_private_repo(base: &str, token: &str, name: &str) -> i64 {
    let (status, repo) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos"),
        token,
        Some(serde_json::json!({ "name": name, "is_private": true })),
    )
    .await;
    assert_eq!(status, 201, "{repo}");
    repo["id"].as_i64().unwrap()
}

#[tokio::test]
async fn a_job_log_is_served_in_pages() {
    let (base, db) = spawn_test_app_with_db().await;
    job_log_pages(&base, &db, "joblogpages").await;
}

/// `GET …/jobs/{job_id}/log` answered 500 to every request on PostgreSQL
/// (card_077b1aab471d).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_job_log_is_served_in_pages_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, db, _dir) = server_app().await;
    job_log_pages(&base, &db, &unique("joblog")).await;
}

async fn job_log_pages(base: &str, db: &rg_db::DatabaseConnection, owner: &str) {
    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    let repo_id = create_private_repo(base, &token, "logs").await;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        repo_id,
        "1234567890123456789012345678901234567890",
        "refs/heads/main",
        "manual",
        None,
    )
    .await
    .unwrap();
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let job = pipeline_ops::create_job(
        db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .unwrap();
    pipeline_ops::update_job_log(db, job.id, "hello wörld")
        .await
        .unwrap();
    pipeline_ops::append_job_log(db, job.id, "終 done")
        .await
        .unwrap();

    let url = format!(
        "{base}/api/v1/repos/{owner}/logs/pipelines/{}/jobs/{}/log",
        pipeline.id, job.id
    );
    let whole = "hello wörld\n終 done";

    // No parameters: how the job page opens.
    let (status, body) = api(reqwest::Method::GET, url.clone(), &token, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"], whole);
    assert_eq!(body["total_length"], 18);

    // Page by page, following the answer's own `next_offset`.
    let mut read = String::new();
    let mut offset = 0;
    while offset < 18 {
        let (status, body) = api(
            reqwest::Method::GET,
            format!("{url}?offset={offset}&limit=5"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, 200, "at {offset}: {body}");
        let next = body["next_offset"].as_u64().unwrap();
        assert!(next > offset, "the page at {offset} made no progress");
        read.push_str(body["content"].as_str().unwrap());
        offset = next;
    }
    assert_eq!(read, whole);

    // Past the end is an empty page, whatever the number.
    for offset in ["18", "4294967296", "9223372036854775806"] {
        let (status, body) = api(
            reqwest::Method::GET,
            format!("{url}?offset={offset}"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, 200, "at {offset}: {body}");
        assert_eq!(body["content"], "");
    }
}

#[tokio::test]
async fn a_comment_reaches_the_people_in_the_thread() {
    let (base, _db) = spawn_test_app_with_db().await;
    comment_notifies_the_thread(&base, "threadowner", "threadmember").await;
}

/// On MySQL no event in an issue or a pull request was delivered to anyone,
/// and nobody was subscribed by taking part (card_be2c9392797f).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_comment_reaches_the_people_in_the_thread_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    comment_notifies_the_thread(&base, &unique("towner"), &unique("tmember")).await;
}

/// Ask `url` until `accepts` likes the answer: delivery is detached from the
/// request that caused it.
async fn eventually(
    url: &str,
    token: &str,
    what: &str,
    accepts: impl Fn(&serde_json::Value) -> bool,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let (status, body) = api(reqwest::Method::GET, url.to_string(), token, None).await;
        assert_eq!(status, 200, "{body}");
        if accepts(&body) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what} never arrived: {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn comment_notifies_the_thread(base: &str, owner: &str, member: &str) {
    let (owner_token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    let (member_token, _) = register_full(base, member, &format!("{member}@example.com")).await;
    create_private_repo(base, &owner_token, "thread").await;
    let repo = format!("{base}/api/v1/repos/{owner}/thread");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo}/collaborators"),
        &owner_token,
        Some(serde_json::json!({ "username": member, "permission": "read" })),
    )
    .await;
    assert!(status == 200 || status == 201, "{status} {body}");
    let (status, issue) = api(
        reqwest::Method::POST,
        format!("{repo}/issues"),
        &owner_token,
        Some(serde_json::json!({ "title": "Thread" })),
    )
    .await;
    assert_eq!(status, 201, "{issue}");
    let thread = format!("{repo}/issues/{}", issue["number"].as_i64().unwrap());
    let inbox = format!("{base}/api/v1/notifications?per_page=100");
    let told = |reason: &'static str| {
        move |body: &serde_json::Value| {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["subject_type"] == "issue" && note["reason"] == reason)
        }
    };
    let subscribed_as = |reason: &'static str| {
        move |body: &serde_json::Value| body["subscribed"] == true && body["reason"] == reason
    };
    let subscription = format!("{thread}/subscription");
    eventually(
        &subscription,
        &owner_token,
        "the author's subscription",
        subscribed_as("author"),
    )
    .await;

    // The member comments: the author, who follows the issue, is told, and the
    // member follows it from here on.
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{thread}/comments"),
        &member_token,
        Some(serde_json::json!({ "body": "I can reproduce" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    eventually(
        &inbox,
        &owner_token,
        "the author's notification",
        told("participating"),
    )
    .await;
    eventually(
        &subscription,
        &member_token,
        "the commenter's subscription",
        subscribed_as("commented"),
    )
    .await;

    // The author answers and names the member.
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{thread}/comments"),
        &owner_token,
        Some(serde_json::json!({ "body": format!("Thanks @{member}") })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    eventually(
        &inbox,
        &member_token,
        "the commenter's notification",
        told("mention"),
    )
    .await;
}
