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

#[tokio::test]
async fn text_no_column_can_hold_is_a_bad_request() {
    let (base, _db) = spawn_test_app_with_db().await;
    unstorable_text_is_refused(&base, "unstorable").await;
}

/// PostgreSQL answered 500 to a NUL in any text, with no account needed to send
/// one, and MySQL to any name past its `VARCHAR(255)` (card_eccda2fd5010).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn text_no_column_can_hold_is_a_bad_request_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    unstorable_text_is_refused(&base, &unique("unstorable")).await;
    an_upload_is_not_text(&base, &unique("uploads")).await;
}

/// A file that reads `\u0000` is not a request with a NUL in it, whatever type
/// the client gives it. Its name and the text read out of it still are text
/// (review of card_eccda2fd5010, R3).
#[tokio::test]
async fn an_upload_keeps_its_bytes_whatever_type_it_is_sent_as() {
    let (base, _db) = spawn_test_app_with_db().await;
    an_upload_is_not_text(&base, "uploads").await;
}

async fn an_upload_is_not_text(base: &str, owner: &str) {
    use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
    use reqwest::Method;
    use serde_json::json;
    use sha2::Digest as _;

    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    create_private_repo(base, &token, "files").await;
    let repo = format!("{base}/api/v1/repos/{owner}/files");
    let (status, body) = api(
        Method::POST,
        format!("{repo}/contents/README.md"),
        &token,
        Some(json!({ "content": "hello", "message": "first" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, release) = api(
        Method::POST,
        format!("{repo}/releases"),
        &token,
        Some(json!({ "tag_name": "v1", "target_commitish": "main", "title": "v1" })),
    )
    .await;
    assert_eq!(status, 201, "{release}");
    let assets = format!("{repo}/releases/{}/assets", release["id"].as_i64().unwrap());

    let client = reqwest::Client::new();
    let send = |method: Method, url: String, media_type: &str, name: &str, body: Vec<u8>| {
        client
            .request(method, url)
            .bearer_auth(&token)
            .header(CONTENT_TYPE, media_type)
            .header(
                CONTENT_DISPOSITION,
                format!("attachment; filename*=UTF-8''{name}"),
            )
            .body(body)
            .send()
    };
    let mut wrong = Vec::new();

    for (number, media_type) in [
        "application/json",
        "application/vnd.cyclonedx+json",
        "application/octet-stream",
    ]
    .into_iter()
    .enumerate()
    {
        let file = format!(r#"{{"number": {number}, "text": "a\u0000b"}}"#).into_bytes();
        let oid = hex::encode(sha2::Sha256::digest(&file));
        for (method, url, name) in [
            (Method::POST, assets.clone(), format!("{number}.json")),
            (
                Method::PUT,
                format!("{repo}/lfs/objects/{oid}"),
                "object".to_owned(),
            ),
            (
                Method::POST,
                format!("{repo}/packages/generic/publish?name=report&version={number}.0.0"),
                "report.json".to_owned(),
            ),
        ] {
            let sent = send(method, url.clone(), media_type, &name, file.clone())
                .await
                .unwrap();
            let status = sent.status();
            let answer = sent.text().await.unwrap();
            if !status.is_success() {
                wrong.push(format!("{url} as {media_type} -> {status} {answer}"));
                continue;
            }
            let stored = if url == assets {
                let asset: serde_json::Value = serde_json::from_str(&answer).unwrap();
                format!("{repo}/releases/assets/{}/download", asset["id"])
            } else if url.contains("/lfs/") {
                url.clone()
            } else {
                format!("{repo}/packages/generic/report/{number}.0.0/report.json")
            };
            let kept = client
                .get(&stored)
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            let status = kept.status();
            if status != 200 || kept.bytes().await.unwrap() != file {
                wrong.push(format!("{stored} -> {status}, or other bytes"));
            }
        }
    }

    let manifest = br#"{"name":"nul-text","version":"1.0.0","description":"a\u0000b"}"#;
    for (url, name, body) in [
        (assets.clone(), "a%00b", b"x".to_vec()),
        (
            format!("{repo}/packages/generic/publish?name=named&version=1.0.0"),
            "a%00b",
            b"x".to_vec(),
        ),
        (
            format!("{repo}/packages/npm/publish"),
            "nul-text-1.0.0.tgz",
            crate::package_format_e2e_tests::tar_gz(&[(
                "package/package.json",
                manifest.as_slice(),
            )]),
        ),
        // The platform is part of what makes a gem's version unique, so it is
        // written to a column of its own.
        (
            format!("{repo}/packages/rubygems/publish"),
            "nul-text-1.0.0.gem",
            crate::package_format_e2e_tests::bare_gem(
                "name: nul-text\nversion: '1.0.0'\nplatform: \"a\\0b\"\nsummary: x\n",
            ),
        ),
        (
            format!("{repo}/packages/rubygems/publish"),
            "long-platform-1.0.0.gem",
            crate::package_format_e2e_tests::bare_gem(&format!(
                "name: long-platform\nversion: '1.0.0'\nplatform: {}\nsummary: x\n",
                "a".repeat(300)
            )),
        ),
    ] {
        let refused = send(
            Method::POST,
            url.clone(),
            "application/octet-stream",
            name,
            body,
        )
        .await
        .unwrap();
        let status = refused.status();
        if status != 400 {
            let answer = refused.text().await.unwrap();
            wrong.push(format!("{name} to {url} -> {status} {answer}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn unstorable_text_is_refused(base: &str, owner: &str) {
    use reqwest::Method;
    use serde_json::json;

    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    create_private_repo(base, &token, "texts").await;
    let api_root = format!("{base}/api/v1");
    let repo = format!("{api_root}/repos/{owner}/texts");
    let (status, body) = api(
        Method::POST,
        format!("{repo}/contents/README.md"),
        &token,
        Some(json!({ "content": "hello", "message": "first" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, issue) = api(
        Method::POST,
        format!("{repo}/issues"),
        &token,
        Some(json!({ "title": "Text" })),
    )
    .await;
    assert_eq!(status, 201, "{issue}");
    let issue = format!("{repo}/issues/{}", issue["number"].as_i64().unwrap());
    let (status, board) = api(
        Method::POST,
        format!("{repo}/boards"),
        &token,
        Some(json!({ "name": "Board" })),
    )
    .await;
    assert_eq!(status, 201, "{board}");
    let board = format!("{repo}/boards/{}", board["id"].as_i64().unwrap());

    let long = "x".repeat(300);
    // Every component of it is short, so no file system refuses the ref first.
    let long_branch = vec!["x".repeat(60); 6].join("/");
    let nul = "a\0b";
    let post = Method::POST;
    let cases = [
        // A NUL, in each kind of text and in each place a request carries it.
        (&post, format!("{repo}/issues"), json!({ "title": nul })),
        (
            &post,
            format!("{repo}/issues"),
            json!({ "title": "t", "body": nul }),
        ),
        (&post, format!("{issue}/comments"), json!({ "body": nul })),
        (
            &post,
            format!("{repo}/labels"),
            json!({ "name": nul, "color": "#ff0000" }),
        ),
        (
            &post,
            format!("{repo}/wiki"),
            json!({ "title": "W", "content": nul }),
        ),
        (&Method::PATCH, repo.clone(), json!({ "description": nul })),
        (
            &Method::PATCH,
            format!("{api_root}/users/me"),
            json!({ "bio": nul }),
        ),
        (
            &post,
            format!("{repo}/statuses/{}", "b".repeat(40)),
            json!({ "state": "success", "context": "c", "description": nul }),
        ),
        (
            &Method::PUT,
            format!("{repo}/actions/variables/NULV"),
            json!({ "value": nul }),
        ),
        (
            &post,
            format!("{api_root}/users/login"),
            json!({ "login": nul, "password": "x" }),
        ),
        (
            &post,
            format!("{api_root}/users/register"),
            json!({ "username": "nuluser", "email": "n\0ul@example.com", "password": "Qz7$wRtm" }),
        ),
        (
            &post,
            format!("{repo}/contents/nul.txt"),
            json!({ "content": "x", "message": nul }),
        ),
        (
            &Method::GET,
            format!("{api_root}/search?q=a%00b"),
            json!(null),
        ),
        (
            &Method::GET,
            format!("{api_root}/repos/a%00b/texts"),
            json!(null),
        ),
        // A name past the column it is stored in.
        (
            &post,
            format!("{api_root}/users/tokens"),
            json!({ "name": long }),
        ),
        (&post, format!("{repo}/boards"), json!({ "name": long })),
        (&Method::PATCH, board.clone(), json!({ "name": long })),
        (&post, format!("{board}/columns"), json!({ "name": long })),
        (
            &post,
            format!("{repo}/branches"),
            json!({ "name": long_branch }),
        ),
        (
            &post,
            format!("{repo}/pulls"),
            json!({ "title": "t", "head": long_branch, "base": "main" }),
        ),
        (
            &Method::PATCH,
            repo.clone(),
            json!({ "default_branch": long_branch }),
        ),
        (
            &post,
            format!("{api_root}/repos"),
            json!({ "name": "longdefault", "default_branch": long_branch }),
        ),
        (
            &post,
            format!("{api_root}/users/register"),
            json!({
                "username": "longmail",
                "email": format!("{long}@example.com"),
                "password": "Qz7$wRtm",
            }),
        ),
    ];
    let mut wrong = Vec::new();
    for (method, url, body) in cases {
        let sent = (!body.is_null()).then(|| body.clone());
        let (status, answer) = api(method.clone(), url.clone(), &token, sent).await;
        let message = answer["error"]["message"].as_str().unwrap_or_default();
        // The refusal says what is wrong with the text.
        if status != 400 || !(message.contains("NUL") || message.contains("at most")) {
            let body: String = body.to_string().chars().take(80).collect();
            wrong.push(format!("{method} {url} {body} -> {status} {answer}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // A file is bytes, not text in a column: a NUL in one is stored as before.
    let (status, body) = api(
        Method::POST,
        format!("{repo}/contents/data.bin"),
        &token,
        Some(json!({ "content": nul, "message": "a NUL in a file" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // The two characters `\0` spelled out are ordinary text.
    let (status, body) = api(
        Method::POST,
        format!("{repo}/issues"),
        &token,
        Some(json!({ "title": "a literal \\u0000 in a title" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
}

#[tokio::test]
async fn a_push_to_a_branch_in_another_case_leaves_the_pull_request_alone() {
    let (base, _db) = spawn_test_app_with_db().await;
    branches_in_two_cases(&base, "branchcase").await;
}

/// MySQL compared branch names without their case, so anyone who could push a
/// branch `Feature` changed what the pull request of `feature` would merge
/// (card_4ca2a54bcbd1).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_push_to_a_branch_in_another_case_leaves_the_pull_request_alone_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    branches_in_two_cases(&base, &unique("branchcase")).await;
}

/// Commit `path` to `branch` and answer the new commit.
async fn commit(repo: &str, token: &str, branch: &str, path: &str, content: &str) -> String {
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo}/contents/{path}"),
        token,
        Some(serde_json::json!({
            "branch": branch,
            "content": content,
            "message": format!("add {path}"),
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["commit_sha"].as_str().unwrap().to_string()
}

async fn branches_in_two_cases(base: &str, owner: &str) {
    use reqwest::Method;
    use serde_json::json;

    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    create_private_repo(base, &token, "cases").await;
    let repo = format!("{base}/api/v1/repos/{owner}/cases");
    commit(&repo, &token, "main", "base.txt", "base").await;
    for branch in ["feature", "Feature"] {
        let (status, body) = api(
            Method::POST,
            format!("{repo}/branches"),
            &token,
            Some(json!({ "name": branch, "from": "main" })),
        )
        .await;
        assert_eq!(status, 201, "{body}");
    }
    let reviewed = commit(&repo, &token, "feature", "good.txt", "reviewed").await;
    let (status, pull) = api(
        Method::POST,
        format!("{repo}/pulls"),
        &token,
        Some(json!({ "title": "reviewed", "head": "feature", "base": "main" })),
    )
    .await;
    assert_eq!(status, 201, "{pull}");
    let pull = format!("{repo}/pulls/{}", pull["number"].as_i64().unwrap());

    // The head is moved by a hook that runs after the push has answered, so
    // the pull request is watched for a while rather than read once.
    commit(&repo, &token, "Feature", "evil.txt", "unreviewed").await;
    for _ in 0..30 {
        let (status, body) = api(Method::GET, pull.clone(), &token, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["head_sha"],
            reviewed.as_str(),
            "a push to `Feature` moved the pull request of `feature`"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Its own branch still moves it.
    let next = commit(&repo, &token, "feature", "more.txt", "more").await;
    eventually(&pull, &token, "the new head", |body| {
        body["head_sha"] == next.as_str()
    })
    .await;
}

#[tokio::test]
async fn the_code_index_keeps_files_that_differ_in_case() {
    let (base, _db) = spawn_test_app_with_db().await;
    files_in_two_cases_are_indexed(&base, "filecase").await;
}

/// A push of `needle.rs` took `Needle.rs` out of the code index on MySQL
/// (card_4ca2a54bcbd1).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn the_code_index_keeps_files_that_differ_in_case_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    files_in_two_cases_are_indexed(&base, &unique("filecase")).await;
}

async fn files_in_two_cases_are_indexed(base: &str, owner: &str) {
    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    create_private_repo(base, &token, "files").await;
    let repo = format!("{base}/api/v1/repos/{owner}/files");
    commit(&repo, &token, "main", "Needle.rs", "fn zzupperneedle() {}").await;
    let ai = format!("{base}/api/v1/ai/repos/{owner}/files");
    let (status, body) = api(reqwest::Method::POST, format!("{ai}/index"), &token, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["indexed_files"], 1, "{body}");

    commit(&repo, &token, "main", "needle.rs", "fn zzlowerneedle() {}").await;
    let finds = |path: &'static str| {
        move |hits: &serde_json::Value| {
            hits.as_array()
                .is_some_and(|hits| hits.iter().any(|hit| hit["file_path"] == path))
        }
    };
    eventually(
        &format!("{ai}/search/code?q=zzlowerneedle"),
        &token,
        "the pushed file",
        finds("needle.rs"),
    )
    .await;
    let (status, body) = api(
        reqwest::Method::GET,
        format!("{ai}/search/code?q=zzupperneedle"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        finds("Needle.rs")(&body),
        "the push of `needle.rs` took `Needle.rs` out of the index: {body}"
    );
}

/// MySQL finds a repository under another spelling of its name. The files of a
/// package belong to the repository all the same: moving or deleting it goes by
/// the name in its row (card_41c9b9bc7f38).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_package_is_stored_under_the_repositorys_own_name() {
    use sea_orm::ConnectionTrait as _;

    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, db, _dir) = server_app().await;
    let owner = unique("spelled");
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.com")).await;
    let repo_id = create_private_repo(&base, &token, "MyRepo").await;
    let published = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/{owner}/myrepo/packages/generic/publish?name=tool&version=1.0.0"
        ))
        .bearer_auth(&token)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"tool.bin\"",
        )
        .body("bytes")
        .send()
        .await
        .unwrap()
        .status();
    if db.get_database_backend() != sea_orm::DatabaseBackend::MySql {
        assert_eq!(published, 404, "another name is another repository here");
        return;
    }
    assert_eq!(published, 201);
    let stored = rg_db::ops::package_file_ops::list_storage_paths_by_repo(&db, repo_id)
        .await
        .unwrap();
    let own = format!("packages/{owner}/MyRepo/");
    assert!(
        stored.len() == 1 && stored[0].starts_with(&own),
        "{stored:?} is not under {own}"
    );
}
