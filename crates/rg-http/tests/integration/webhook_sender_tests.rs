//! Every webhook says who did what it tells of: `sender`, at the top of the body
//! (card_788b6825b9c5).

use std::collections::BTreeMap;
use std::path::Path;

use reqwest::Method;
use serde_json::{json, Value};

use crate::common::{create_initialised_repo, register_full, spawn_test_app_with_db};

fn git(cwd: &Path, args: &[&str]) {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git")
        .run(
            &[
                &["-c", "user.name=T", "-c", "user.email=t@example.com"],
                args,
            ]
            .concat(),
            Some(cwd),
        )
        .expect("git runs");
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
}

/// What `hook` has been sent, by event, once it is `enough`.
async fn deliveries_until(
    db: &rg_db::DatabaseConnection,
    hook: i64,
    enough: impl Fn(&BTreeMap<String, Vec<Value>>) -> bool,
) -> BTreeMap<String, Vec<Value>> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut sent: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for delivery in rg_core::webhook::service::list_deliveries(db, hook)
            .await
            .expect("list the deliveries")
        {
            let body = delivery.request_payload.as_deref().expect("a body");
            sent.entry(delivery.event)
                .or_default()
                .push(serde_json::from_str(body).expect("JSON"));
        }
        if enough(&sent) {
            return sent;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "not enough was sent: {:?}",
            sent.keys()
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// The owner sets the stage before anybody listens; from then on the maintainer
/// does everything, on what is the owner's, but for one approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_event_names_who_did_it() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner, owner_id) = register_full(&base, "owner", "owner@example.com").await;
    let (maintainer, maintainer_id) = register_full(&base, "hand", "hand@example.com").await;
    create_initialised_repo(&base, &owner, "app").await;
    let http = reqwest::Client::new();
    let ask = |token: &str, method: Method, path: &str, body: Value| {
        let request = http
            .request(method, format!("{base}/api/v1{path}"))
            .bearer_auth(token)
            .json(&body);
        let path = path.to_string();
        async move {
            let response = request.send().await.expect("an answer");
            let status = response.status();
            let body = response.text().await.expect("a body");
            assert!(status.is_success(), "{path}: {status} {body}");
            serde_json::from_str::<Value>(&body).unwrap_or_default()
        }
    };
    let repo = "/repos/owner/app";
    let by_owner = |method, path: &str, body| ask(&owner, method, &format!("{repo}{path}"), body);
    let act = |method, path: &str, body| ask(&maintainer, method, &format!("{repo}{path}"), body);

    by_owner(
        Method::POST,
        "/collaborators",
        json!({ "user_id": maintainer_id, "permission": "write" }),
    )
    .await;
    by_owner(
        Method::POST,
        "/labels",
        json!({ "name": "bug", "color": "#ff0000" }),
    )
    .await;
    let issue =
        by_owner(Method::POST, "/issues", json!({ "title": "one" })).await["number"].clone();
    let milestone =
        by_owner(Method::POST, "/milestones", json!({ "title": "v1" })).await["id"].clone();
    let release = by_owner(
        Method::POST,
        "/releases",
        json!({ "tag_name": "v1", "title": "v1", "target_commitish": "main", "is_draft": true }),
    )
    .await["id"]
        .clone();
    // Nobody is there to take it: the delivery is written down all the same.
    let hook = by_owner(
        Method::POST,
        "/hooks",
        json!({
            "url": "https://hooks.example.invalid/all",
            "events": rg_core::webhook::service::WEBHOOK_EVENTS,
        }),
    )
    .await["id"]
        .as_i64()
        .expect("a hook id");

    act(Method::POST, "/issues", json!({ "title": "two" })).await;
    let issue = format!("/issues/{issue}");
    for change in [
        json!({ "title": "changed" }),
        json!({ "labels": ["bug"] }),
        json!({ "assignee_id": owner_id }),
        json!({ "state": "closed" }),
    ] {
        act(Method::PATCH, &issue, change).await;
    }
    act(
        Method::POST,
        &format!("{issue}/comments"),
        json!({ "body": "done" }),
    )
    .await;
    act(
        Method::PATCH,
        &format!("/milestones/{milestone}"),
        json!({ "state": "closed" }),
    )
    .await;
    act(
        Method::POST,
        "/wiki",
        json!({ "title": "Home", "content": "one" }),
    )
    .await;
    act(Method::PATCH, "/wiki/Home", json!({ "content": "two" })).await;
    act(Method::DELETE, "/wiki/Home", json!({})).await;
    // The owner's draft: whoever publishes it is the sender, not its author.
    let release = format!("/releases/{release}");
    act(Method::PATCH, &release, json!({ "is_draft": false })).await;
    act(Method::DELETE, &release, json!({})).await;

    // `git push`, of branches and a tag, and of what a pull request is about.
    let token = ask(
        &maintainer,
        Method::POST,
        "/users/tokens",
        json!({ "name": "git", "scopes": "repo" }),
    )
    .await["token"]
        .as_str()
        .expect("a token")
        .to_string();
    let url = format!(
        "http://hand:{token}@{}/owner/app.git",
        base.trim_start_matches("http://")
    );
    let dir = tempfile::tempdir().expect("a directory");
    let root = dir.path().to_path_buf();
    let work = root.join("work");
    let steps = move |steps: Vec<Vec<&'static str>>| {
        let work = work.clone();
        tokio::task::spawn_blocking(move || steps.iter().for_each(|args| git(&work, args)))
    };
    tokio::task::spawn_blocking(move || git(&root, &["clone", "-q", &url, "work"]))
        .await
        .expect("clone");
    let commit = || vec!["commit", "-q", "--allow-empty", "-m", "more"];
    steps(vec![
        vec!["checkout", "-q", "-b", "gone"],
        commit(),
        vec!["tag", "t1"],
        vec!["push", "-q", "origin", "gone", "t1"],
        vec!["push", "-q", "origin", ":gone", ":t1"],
        vec!["checkout", "-q", "-b", "topic"],
        vec!["push", "-q", "origin", "topic"],
    ])
    .await
    .expect("push");
    let pull = act(
        Method::POST,
        "/pulls",
        json!({ "title": "topic", "head": "topic", "base": "main" }),
    )
    .await["number"]
        .clone();
    let pull = format!("/pulls/{pull}");
    steps(vec![commit(), vec!["push", "-q", "origin", "topic"]])
        .await
        .expect("push again");
    // The hooks of a push run after its answer, and only an open pull request is
    // told of it.
    deliveries_until(&db, hook, |sent| {
        sent.contains_key("pull_request.synchronize")
    })
    .await;
    act(
        Method::POST,
        &format!("{pull}/reviewers"),
        json!({ "username": "owner" }),
    )
    .await;
    act(Method::PATCH, &pull, json!({ "state": "closed" })).await;
    act(Method::PATCH, &pull, json!({ "state": "open" })).await;
    // The owner's approval sets the server going; the merge is the maintainer's,
    // who had asked for it.
    by_owner(
        Method::POST,
        "/branches/protection",
        json!({
            "branch_name": "main", "require_pr": true,
            "require_approval": true, "required_approvals": 1,
        }),
    )
    .await;
    let head = crate::common::head_of(&format!("{base}/api/v1{repo}{pull}"), &maintainer).await;
    act(
        Method::PUT,
        &format!("{pull}/auto-merge"),
        json!({ "strategy": "merge", "head_sha": head }),
    )
    .await;
    by_owner(
        Method::POST,
        &format!("{pull}/reviews"),
        json!({ "action": "approve", "commit_id": head }),
    )
    .await;

    // Everything but `ci.status`: no pipeline runs here.
    let owed: Vec<&str> = rg_core::webhook::service::WEBHOOK_EVENTS
        .into_iter()
        .filter(|event| *event != "ci.status")
        .collect();
    let sent = deliveries_until(&db, hook, |sent| {
        owed.iter().all(|event| sent.contains_key(*event))
            && sent["push"]
                .iter()
                .any(|push| push["ref"] == "refs/heads/main")
    })
    .await;
    for (event, bodies) in &sent {
        let by = match event.as_str() {
            "pull_request.review_submitted" => json!({ "id": owner_id, "login": "owner" }),
            _ => json!({ "id": maintainer_id, "login": "hand" }),
        };
        for body in bodies {
            assert_eq!(body["sender"], by, "{event}: {body}");
        }
    }
    // What receivers read before is where it was.
    assert_eq!(sent["push"][0]["repository"]["full_name"], "owner/app");
    assert_eq!(sent["issue.closed"][0]["issue"]["title"], "changed");
    assert_eq!(sent["release.created"][0]["release"]["author_id"], owner_id);
}
