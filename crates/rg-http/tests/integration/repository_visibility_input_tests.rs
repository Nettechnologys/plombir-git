//! The visibility a client asked for is the visibility the repository gets.
//!
//! Two ways to end up with a public repository nobody asked for: `POST /repos`
//! dropped the field a GitHub or Gitea client sends (`private`) as unknown and
//! took its own default, and an import created its target public without
//! offering the choice at all.

use crate::common::{register_full, spawn_test_app};
use serde_json::{json, Value};

/// `.invalid` never resolves (RFC 6761): the import fails in its worker, after
/// the target repository was created.
const SOURCE_URL: &str = "https://example.invalid/octo/widgets.git";

async fn post(base: &str, token: &str, path: &str, body: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn patch(base: &str, token: &str, path: &str, body: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .patch(format!("{base}/api/v1{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// What somebody without an account gets for the repository.
async fn anonymous_status(base: &str, owner: &str, name: &str) -> u16 {
    reqwest::get(format!("{base}/api/v1/repos/{owner}/{name}"))
        .await
        .expect("request")
        .status()
        .as_u16()
}

/// Import into `name` and wait until its worker is done with it.
async fn import(base: &str, token: &str, owner: &str, name: &str, visibility: Value) {
    let mut body = json!({
        "platform": "git",
        "source_url": SOURCE_URL,
        "target_owner": owner,
        "target_name": name,
    });
    for (key, value) in visibility.as_object().expect("an object") {
        body[key] = value.clone();
    }
    let (status, task) = post(base, token, "/imports", body).await;
    assert_eq!(status, 201, "baseline: the import was accepted: {task}");
    let id = task["id"].as_i64().expect("task id");

    for _ in 0..300 {
        let task: Value = reqwest::Client::new()
            .get(format!("{base}/api/v1/imports/{id}"))
            .bearer_auth(token)
            .send()
            .await
            .expect("read the import task")
            .json()
            .await
            .expect("the import task");
        if matches!(task["status"].as_str(), Some("completed" | "failed")) {
            assert!(
                task["repo_id"].is_i64(),
                "the import ended before it created its target: {task}"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the import never finished");
}

#[tokio::test]
async fn private_means_is_private_when_a_repository_is_created_or_edited() {
    let base = spawn_test_app().await;
    let (token, _) = register_full(&base, "vis-owner", "vis-owner@example.com").await;

    let (status, repo) = post(
        &base,
        &token,
        "/repos",
        json!({ "name": "plans", "private": true }),
    )
    .await;
    assert_eq!(status, 201, "{repo}");
    assert_eq!(repo["is_private"], json!(true), "{repo}");
    assert_eq!(anonymous_status(&base, "vis-owner", "plans").await, 404);

    let (status, repo) = patch(
        &base,
        &token,
        "/repos/vis-owner/plans",
        json!({ "private": false }),
    )
    .await;
    assert_eq!(status, 200, "{repo}");
    assert_eq!(anonymous_status(&base, "vis-owner", "plans").await, 200);

    let (status, repo) = patch(
        &base,
        &token,
        "/repos/vis-owner/plans",
        json!({ "private": true }),
    )
    .await;
    assert_eq!(status, 200, "{repo}");
    assert_eq!(anonymous_status(&base, "vis-owner", "plans").await, 404);
}

#[tokio::test]
async fn a_body_with_both_spellings_is_refused_and_creates_nothing() {
    let base = spawn_test_app().await;
    let (token, _) = register_full(&base, "vis-both", "vis-both@example.com").await;

    let (status, body) = post(
        &base,
        &token,
        "/repos",
        json!({ "name": "torn", "private": true, "is_private": false }),
    )
    .await;

    assert_eq!(status, 400, "{body}");
    let (status, _) = post(&base, &token, "/repos", json!({ "name": "torn" })).await;
    assert_eq!(status, 201, "the refused request left the name taken");
}

#[tokio::test]
async fn an_import_creates_a_private_repository_unless_told_otherwise() {
    let base = spawn_test_app().await;
    let (token, _) = register_full(&base, "vis-import", "vis-import@example.com").await;

    import(&base, &token, "vis-import", "unsaid", json!({})).await;
    assert_eq!(
        anonymous_status(&base, "vis-import", "unsaid").await,
        404,
        "an import that did not state a visibility published its target"
    );

    import(
        &base,
        &token,
        "vis-import",
        "open",
        json!({ "is_private": false }),
    )
    .await;
    assert_eq!(
        anonymous_status(&base, "vis-import", "open").await,
        200,
        "the person asked for a public repository"
    );
}

/// The visibility belongs to the repository the import *creates*.
#[tokio::test]
async fn an_import_leaves_the_visibility_of_an_existing_repository_alone() {
    let base = spawn_test_app().await;
    let (token, _) = register_full(&base, "vis-kept", "vis-kept@example.com").await;
    for (name, is_private) in [("hidden", true), ("shown", false)] {
        let (status, _) = post(
            &base,
            &token,
            "/repos",
            json!({ "name": name, "is_private": is_private }),
        )
        .await;
        assert_eq!(status, 201);
    }

    import(
        &base,
        &token,
        "vis-kept",
        "hidden",
        json!({ "is_private": false }),
    )
    .await;
    import(&base, &token, "vis-kept", "shown", json!({})).await;

    assert_eq!(anonymous_status(&base, "vis-kept", "hidden").await, 404);
    assert_eq!(anonymous_status(&base, "vis-kept", "shown").await, 200);
}
