//! What a user gets from the API when the database is not SQLite.
//!
//! The statements behind these answers were refused by one server backend and
//! accepted by the others, so the feature was dead on that backend alone while
//! every test, on SQLite, was green. Each scenario runs on SQLite with the
//! ordinary suite, and on SQLite, PostgreSQL and MySQL in the
//! `forge-journeys` job, which passes the server databases in
//! `PLOMBIR_GIT_TEST_DATABASE_URL`.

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

/// A package is published to the repository of the very name, on MySQL too, and
/// its files lie under that name: moving or deleting the repository goes by it
/// (card_41c9b9bc7f38).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_package_is_stored_under_the_repositorys_own_name() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, db, _dir) = server_app().await;
    let owner = unique("spelled");
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.com")).await;
    let repo_id = create_private_repo(&base, &token, "MyRepo").await;
    for (name, status) in [("myrepo", 404), ("MyRepo", 201)] {
        let published = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/repos/{owner}/{name}/packages/generic/publish?name=tool&version=1.0.0"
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
        assert_eq!(published, status, "{name}");
    }
    let stored = rg_db::ops::package_file_ops::list_storage_paths_by_repo(&db, repo_id)
        .await
        .unwrap();
    let own = format!("packages/{owner}/MyRepo/");
    assert!(
        stored.len() == 1 && stored[0].starts_with(&own),
        "{stored:?} is not under {own}"
    );
}

// ── Whole journeys ──────────────────────────────────────────────────────────
//
// What a person does on a forge, start to end, on every database: a feature
// that one backend refuses outright fails here, whichever statement it is
// (card_e3f080a1e030). `a_comment_reaches_the_people_in_the_thread` above is
// the first of them.

/// Ask `url` with `token` and answer the body of the `200` it must give.
async fn read(url: &str, token: &str) -> serde_json::Value {
    let (status, body) = api(reqwest::Method::GET, url.to_string(), token, None).await;
    assert_eq!(status, 200, "GET {url}: {body}");
    body
}

/// Send `body` to `url` and answer the body of the reply, whose status must be
/// `expected`.
async fn send(url: &str, token: &str, body: serde_json::Value, expected: u16) -> serde_json::Value {
    let (status, answer) = api(reqwest::Method::POST, url.to_string(), token, Some(body)).await;
    assert_eq!(status, expected, "POST {url}: {answer}");
    answer
}

/// Give `name` the rights of `permission` on `repo`.
async fn invite(repo: &str, token: &str, name: &str, permission: &str) {
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo}/collaborators"),
        token,
        Some(serde_json::json!({ "username": name, "permission": permission })),
    )
    .await;
    assert!(status == 200 || status == 201, "{status} {body}");
}

#[tokio::test]
async fn a_pull_request_is_opened_reviewed_and_merged() {
    let (base, _db) = spawn_test_app_with_db().await;
    pull_request_to_merge(&base, "mergeowner", "mergeauthor").await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_pull_request_is_opened_reviewed_and_merged_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    pull_request_to_merge(&base, &unique("mowner"), &unique("mauthor")).await;
}

async fn pull_request_to_merge(base: &str, owner: &str, author: &str) {
    use serde_json::json;

    let (owner_token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    let (author_token, _) = register_full(base, author, &format!("{author}@example.com")).await;
    create_private_repo(base, &owner_token, "code").await;
    let repo = format!("{base}/api/v1/repos/{owner}/code");
    commit(&repo, &owner_token, "main", "base.txt", "base").await;
    invite(&repo, &owner_token, author, "write").await;
    send(
        &format!("{repo}/branches"),
        &author_token,
        json!({ "name": "feature", "from": "main" }),
        201,
    )
    .await;
    let head = commit(
        &repo,
        &author_token,
        "feature",
        "feature.txt",
        "merged text",
    )
    .await;
    let pull = send(
        &format!("{repo}/pulls"),
        &author_token,
        json!({ "title": "A feature", "body": "What it does", "head": "feature", "base": "main" }),
        201,
    )
    .await;
    assert_eq!(pull["head_sha"], head.as_str(), "{pull}");
    let pull = format!("{repo}/pulls/{}", pull["number"].as_i64().unwrap());

    // The owner approves it, and the author hears of it.
    send(
        &format!("{pull}/reviews"),
        &owner_token,
        json!({ "action": "approve", "body": "Looks right" }),
        201,
    )
    .await;
    eventually(
        &format!("{base}/api/v1/notifications?per_page=100"),
        &author_token,
        "the notification about the review",
        |body| {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["subject_type"] == "pull_request")
        },
    )
    .await;

    let (status, merged) = api(
        reqwest::Method::POST,
        format!("{pull}/merge"),
        &owner_token,
        Some(json!({ "strategy": "merge" })),
    )
    .await;
    assert_eq!(status, 200, "{merged}");
    let settled = read(&pull, &author_token).await;
    assert_eq!(settled["state"], "merged", "{settled}");
    let file = read(&format!("{repo}/blob/feature.txt?ref=main"), &author_token).await;
    assert!(
        file.to_string().contains("merged text"),
        "the merge put the branch into `main`: {file}"
    );
    let listed = read(&format!("{repo}/pulls?state=merged"), &author_token).await;
    assert!(
        listed.to_string().contains("A feature"),
        "the list of merged pull requests: {listed}"
    );
}

#[tokio::test]
async fn a_push_runs_a_pipeline_whose_log_is_read_back() {
    let (db, dir) = crate::common::setup_test_db().await;
    push_to_log(&db, &dir, "pipelineowner").await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_push_runs_a_pipeline_whose_log_is_read_back_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (_base, db, dir) = server_app().await;
    push_to_log(&db, &dir, &unique("ciowner")).await;
}

/// The app with the engine production runs, for work a separate runner takes.
async fn ci_app(db: &rg_db::DatabaseConnection, repo_root: std::path::PathBuf) -> String {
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
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    crate::common::wait_for_listener(&addr.to_string()).await;
    format!("http://{addr}")
}

async fn push_to_log(db: &rg_db::DatabaseConnection, dir: &tempfile::TempDir, owner: &str) {
    use serde_json::json;

    let base = &ci_app(db, dir.path().join("ci-repos")).await;
    let (token, owner_id) = register_full(base, owner, &format!("{owner}@example.com")).await;
    // Runners are registered by an administrator of the instance.
    rg_db::ops::user_ops::update_by_id(db, owner_id, None, None, Some(true), None)
        .await
        .unwrap()
        .unwrap();
    create_private_repo(base, &token, "ci").await;
    let repo = format!("{base}/api/v1/repos/{owner}/ci");
    let runner = send(
        &format!("{base}/api/v1/runners/register"),
        &token,
        json!({
            "repository": format!("{owner}/ci"),
            "name": "journey",
            "labels": ["ubuntu-latest"],
        }),
        201,
    )
    .await;
    let runner_token = runner["token"].as_str().unwrap().to_owned();
    let jobs = format!(
        "{base}/api/v1/runners/{}/jobs",
        runner["id"].as_i64().unwrap()
    );

    let sha = commit(
        &repo,
        &token,
        "main",
        ".github/workflows/ci.yml",
        "name: CI\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      \
         - name: Say hello\n        run: echo hello\n",
    )
    .await;

    // The runner's half: take the job, report its step, send its log, finish.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let job = loop {
        let answer = reqwest::Client::new()
            .get(format!("{jobs}/poll?timeout=1"))
            .bearer_auth(&runner_token)
            .header(
                rg_core::ci::RUNNER_PROTOCOL_HEADER,
                rg_core::ci::SCOPED_SECRETS_PROTOCOL,
            )
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let body = answer.text().await.unwrap();
        assert!(status == 200 || status == 204, "poll: {status} {body}");
        if let Ok(job) = serde_json::from_str::<serde_json::Value>(&body) {
            if job["job_id"].is_i64() {
                break job;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the push started no job a runner could take: {}",
            read(&format!("{repo}/pipelines"), &token).await
        );
    };
    let pipeline = format!("{repo}/pipelines/{}", job["pipeline_id"]);
    let job_id = job["job_id"].as_i64().unwrap();
    let job = format!("{jobs}/{job_id}");
    let written = "hello wörld\n終 done\n";
    send(&format!("{job}/start"), &runner_token, json!({}), 200).await;
    for report in [
        json!({ "status": "running" }),
        json!({
            "status": "success", "conclusion": "success", "exit_code": 0, "log": written,
        }),
    ] {
        send(&format!("{job}/steps/1"), &runner_token, report, 200).await;
    }
    let sent = reqwest::Client::new()
        .post(format!("{job}/log"))
        .bearer_auth(&runner_token)
        .header("x-job-log-mode", "replace")
        .body(written)
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "{}", sent.text().await.unwrap());
    send(
        &format!("{job}/finish"),
        &runner_token,
        json!({ "status": "success", "exit_code": 0 }),
        200,
    )
    .await;

    // The person's half: the list, the run, its log and the step's own.
    let listed = read(&format!("{repo}/pipelines"), &token).await;
    assert_eq!(listed["data"][0]["commit_sha"], sha.as_str(), "{listed}");
    assert_eq!(listed["data"][0]["trigger_type"], "push", "{listed}");
    let run = read(&pipeline, &token).await;
    assert_eq!(run["pipeline"]["status"], "success", "{run}");
    let shown = &run["stages"][0]["jobs"][0];
    assert_eq!(shown["status"], "success", "{run}");
    assert_eq!(shown["steps"][0]["status"], "success", "{run}");
    let log = format!("{pipeline}/jobs/{job_id}/log");
    let whole = read(&log, &token).await;
    assert!(
        whole["content"].as_str().unwrap().contains("hello wörld"),
        "{whole}"
    );
    // Cut by characters, wherever the letters of several bytes fall.
    let page = read(&format!("{log}?offset=6&limit=5"), &token).await;
    assert_eq!(page["content"], "wörld", "{page}");
    let step = read(&format!("{pipeline}/jobs/{job_id}/steps/1/log"), &token).await;
    assert!(
        step["content"].as_str().unwrap().contains("終 done"),
        "{step}"
    );
}

#[tokio::test]
async fn search_finds_what_was_just_written() {
    let (base, _db) = spawn_test_app_with_db().await;
    search_finds_everything(&base, "searchowner", "searchguest").await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn search_finds_what_was_just_written_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    search_finds_everything(&base, &unique("sowner"), &unique("sguest")).await;
}

async fn search_finds_everything(base: &str, owner: &str, guest: &str) {
    use serde_json::json;

    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    let (guest_token, _) = register_full(base, guest, &format!("{guest}@example.com")).await;
    // A word of this run alone: the server database keeps the earlier ones.
    let word = unique("needle");
    send(
        &format!("{base}/api/v1/repos"),
        &token,
        json!({ "name": "haystack", "description": format!("holds {word}"), "is_private": true }),
        201,
    )
    .await;
    let repo = format!("{base}/api/v1/repos/{owner}/haystack");
    commit(&repo, &token, "main", "base.txt", "base").await;
    send(
        &format!("{repo}/issues"),
        &token,
        json!({ "title": format!("Lost the {word}"), "body": "in the hay" }),
        201,
    )
    .await;
    send(
        &format!("{repo}/wiki"),
        &token,
        json!({ "title": "Finding it", "content": format!("Look for {word} first") }),
        201,
    )
    .await;
    send(
        &format!("{repo}/branches"),
        &token,
        json!({ "name": "feature", "from": "main" }),
        201,
    )
    .await;
    commit(&repo, &token, "feature", "more.txt", "more").await;
    send(
        &format!("{repo}/pulls"),
        &token,
        json!({ "title": format!("Find {word}"), "head": "feature", "base": "main" }),
        201,
    )
    .await;

    let mut missed = Vec::new();
    for (kind, result_type) in [
        ("repos", "repo"),
        ("issues", "issue"),
        ("wiki", "wiki"),
        ("pulls", "pull"),
        ("all", "issue"),
    ] {
        let url = format!("{base}/api/v1/search?q={word}&type={kind}");
        let (status, found) = api(reqwest::Method::GET, url.clone(), &token, None).await;
        let hit = found["results"].as_array().is_some_and(|results| {
            results
                .iter()
                .any(|hit| hit["result_type"] == result_type && hit["repo_name"] == "haystack")
        });
        if status != 200 || !hit {
            missed.push(format!("{kind} -> {status} {found}"));
        }
        // The repository is private: another account finds nothing in it.
        let (status, found) = api(reqwest::Method::GET, url, &guest_token, None).await;
        if status != 200 || found["total"] != 0 {
            missed.push(format!("{kind} as a stranger -> {status} {found}"));
        }
    }
    let url = format!("{base}/api/v1/search?q={guest}&type=users");
    let (status, found) = api(reqwest::Method::GET, url, &token, None).await;
    if status != 200 || found["results"][0]["title"] != guest {
        missed.push(format!("users -> {status} {found}"));
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

/// Publish `tool` 1.0.0 in `repo`.
async fn publish_tool(repo: &str, token: &str) {
    let published = reqwest::Client::new()
        .post(format!(
            "{repo}/packages/generic/publish?name=tool&version=1.0.0"
        ))
        .bearer_auth(token)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"tool.bin\"",
        )
        .body("the tool's bytes")
        .send()
        .await
        .unwrap();
    let status = published.status();
    assert_eq!(status, 201, "{}", published.text().await.unwrap());
}

/// Download what [`publish_tool`] published.
async fn download_tool(repo: &str, token: &str) -> (u16, String) {
    let answer = reqwest::Client::new()
        .get(format!("{repo}/packages/generic/tool/1.0.0/tool.bin"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (answer.status().as_u16(), answer.text().await.unwrap())
}

#[tokio::test]
async fn a_package_is_published_downloaded_and_deleted() {
    let (base, _db) = spawn_test_app_with_db().await;
    package_from_publish_to_deletion(&base, "packageowner").await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_package_is_published_downloaded_and_deleted_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    package_from_publish_to_deletion(&base, &unique("powner")).await;
}

async fn package_from_publish_to_deletion(base: &str, owner: &str) {
    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    create_private_repo(base, &token, "shelf").await;
    let repo = format!("{base}/api/v1/repos/{owner}/shelf");
    publish_tool(&repo, &token).await;
    let bytes = (200, "the tool's bytes".to_owned());
    assert_eq!(download_tool(&repo, &token).await, bytes);
    assert_eq!(download_tool(&repo, &token).await, bytes);

    let listed = read(&format!("{repo}/packages/generic/list"), &token).await;
    let tool = &listed["packages"][0];
    assert_eq!(tool["name"], "tool", "{listed}");
    assert_eq!(tool["version_count"], 1, "{listed}");
    assert_eq!(tool["latest_version"], "1.0.0", "{listed}");
    // Both downloads are counted, in one sum over the versions.
    assert_eq!(tool["download_count"], 2, "{listed}");

    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo}/packages/generic/tool/1.0.0"),
        &token,
        None,
    )
    .await;
    assert!(status == 200 || status == 204, "{status} {body}");
    assert_eq!(download_tool(&repo, &token).await.0, 404);
}

#[tokio::test]
async fn a_transferred_repository_brings_everything_along() {
    let (base, _db) = spawn_test_app_with_db().await;
    transfer_brings_everything(&base, "transferowner", "transferorg").await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn a_transferred_repository_brings_everything_along_on_a_server_database() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    let (base, _db, _dir) = server_app().await;
    transfer_brings_everything(&base, &unique("towner"), &unique("torg")).await;
}

async fn transfer_brings_everything(base: &str, owner: &str, org: &str) {
    use serde_json::json;

    let (token, _) = register_full(base, owner, &format!("{owner}@example.com")).await;
    send(
        &format!("{base}/api/v1/orgs"),
        &token,
        json!({ "name": org }),
        201,
    )
    .await;
    let repo_id = create_private_repo(base, &token, "moving").await;
    let old = format!("{base}/api/v1/repos/{owner}/moving");
    commit(&old, &token, "main", "kept.txt", "kept text").await;
    let issue = send(
        &format!("{old}/issues"),
        &token,
        json!({ "title": "Kept issue" }),
        201,
    )
    .await;
    publish_tool(&old, &token).await;

    let (status, moved) = api(
        reqwest::Method::POST,
        format!("{old}/transfer"),
        &token,
        Some(json!({ "new_owner": org })),
    )
    .await;
    assert!(status == 200 || status == 201, "{status} {moved}");

    let new = format!("{base}/api/v1/repos/{org}/moving");
    let row = read(&new, &token).await;
    assert_eq!(row["id"], repo_id, "{row}");
    let file = read(&format!("{new}/blob/kept.txt?ref=main"), &token).await;
    assert!(file.to_string().contains("kept text"), "{file}");
    let kept = read(&format!("{new}/issues/{}", issue["number"]), &token).await;
    assert_eq!(kept["title"], "Kept issue", "{kept}");
    assert_eq!(
        download_tool(&new, &token).await,
        (200, "the tool's bytes".to_owned())
    );
    // It is worked in at its new address as it was at the old one.
    commit(&new, &token, "main", "added.txt", "added").await;
}
