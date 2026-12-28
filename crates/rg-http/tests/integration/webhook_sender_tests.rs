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

    // Everything but `ci.status`: no pipeline runs here, see the test below.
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

/// `ci.status` names whoever's the push or the merge was that the pipeline ran for.
/// A merge the server makes later is still the maintainer's, whoever set it going: the
/// owner with an approval, or nobody, when the last check ends. The pipeline goes on
/// being started for the latter, because its jobs get their identity in that name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_names_whose_change_it_ran_for() {
    let (db, dir) = crate::common::setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("a repository root");
    let mut state = crate::common::build_test_app_state_with(
        db.clone(),
        repo_root,
        crate::common::StateOverrides {
            ci_engine: Some(std::sync::Arc::new(rg_ci::CiEngine::new())),
            ..Default::default()
        },
    );
    // A job waits for the runner below to ask for it.
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address").to_string();
    let app = rg_http::create_router_for_test(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    crate::common::wait_for_listener(&address).await;
    let base = format!("http://{address}");

    let (owner, owner_id) = register_full(&base, "owner", "owner@example.com").await;
    let (hand, hand_id) = register_full(&base, "hand", "hand@example.com").await;
    let repo_id = create_initialised_repo(&base, &owner, "app").await;
    let http = reqwest::Client::new();
    let ask = |token: &str, method: Method, path: &str, body: Value| {
        let request = http
            .request(method, format!("{base}/api/v1/repos/owner/app{path}"))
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
    let (runner, runner_token) =
        rg_db::ops::runner_ops::register_runner(&db, None, repo_id, "one", "[]", None, None, None)
            .await
            .expect("a runner");
    let hook = ask(
        &owner,
        Method::POST,
        "/hooks",
        json!({ "url": "https://hooks.example.invalid/ci", "events": ["ci.status"] }),
    )
    .await["id"]
        .as_i64()
        .expect("a hook id");
    // Run every job there is until `count` pipelines have ended, and say of each what
    // it ran for, whom it was started for and whom its webhook names.
    let ended = async |count: usize| {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let jobs = format!("{base}/api/v1/runners/{}/jobs", runner.id);
            let job = http
                .get(format!("{jobs}/poll?timeout=1"))
                .bearer_auth(&runner_token)
                .header(
                    rg_core::ci::RUNNER_PROTOCOL_HEADER,
                    rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL.to_string(),
                )
                .send()
                .await
                .expect("poll")
                .bytes()
                .await
                .expect("a body");
            // Nothing at all when there is no job.
            let job: Value = serde_json::from_slice(&job).unwrap_or_default();
            if let Some(job) = job["job_id"].as_i64() {
                let done = json!({ "status": "success", "exit_code": 0 });
                for (step, body) in [("start", json!({})), ("finish", done)] {
                    let answer = http
                        .post(format!("{jobs}/{job}/{step}"))
                        .bearer_auth(&runner_token)
                        .json(&body)
                        .send()
                        .await
                        .expect("an answer");
                    assert_eq!(answer.status(), 200, "{step}");
                }
                continue;
            }
            let mut told = Vec::new();
            for delivery in rg_core::webhook::service::list_deliveries(&db, hook)
                .await
                .expect("list the deliveries")
            {
                let body = delivery.request_payload.as_deref().expect("a body");
                let body: Value = serde_json::from_str(body).expect("JSON");
                let id = body["pipeline_id"].as_i64().expect("a pipeline");
                let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, id)
                    .await
                    .expect("read it")
                    .expect("the pipeline");
                let of = format!("{} {}", pipeline.trigger_type, pipeline.ref_name);
                told.push((id, of, pipeline.triggered_by, body["sender"]["id"].as_i64()));
            }
            if told.len() >= count {
                assert_eq!(told.len(), count, "{told:?}");
                told.sort();
                return told
                    .into_iter()
                    .map(|(_, of, started_for, sender)| (of, started_for, sender))
                    .collect::<Vec<_>>();
            }
            assert!(tokio::time::Instant::now() < deadline, "only {told:?}");
        }
    };
    let row = |of: &str, started_for: Option<i64>, sender: Option<i64>| {
        (of.to_string(), started_for, sender)
    };
    let (by_owner, by_hand) = (Some(owner_id), Some(hand_id));

    ask(
        &owner,
        Method::POST,
        "/collaborators",
        json!({ "user_id": hand_id, "permission": "write" }),
    )
    .await;
    ask(
        &owner,
        Method::POST,
        "/contents/.gitea/workflows/ci.yml",
        json!({
            "content": "on: [push, pull_request]\njobs:\n  build:\n    steps:\n      - run: 'true'\n",
            "message": "ci",
        }),
    )
    .await;
    let mut expected = vec![row("push refs/heads/main", by_owner, by_owner)];
    assert_eq!(ended(1).await, expected);

    // `main` is itself what a pull request is about, so a merge into it is a new head.
    // It is told of beside the push of `main`, before it.
    ask(
        &hand,
        Method::POST,
        "/branches",
        json!({ "name": "stable" }),
    )
    .await;
    expected.push(row("push refs/heads/stable", by_hand, by_hand));
    assert_eq!(ended(2).await, expected);
    ask(
        &owner,
        Method::POST,
        "/pulls",
        json!({ "title": "release", "head": "main", "base": "stable" }),
    )
    .await;
    expected.push(row("pull_request refs/pull/1/head", by_owner, by_owner));
    assert_eq!(ended(3).await, expected);
    ask(
        &owner,
        Method::POST,
        "/branches/protection",
        json!({
            "branch_name": "main", "require_pr": true, "require_status_check": true,
            "require_approval": true, "required_approvals": 1,
        }),
    )
    .await;

    // The first is approved when its checks are done, the second before that.
    for (number, checks_first) in [(2, true), (3, false)] {
        let branch = format!("topic-{number}");
        ask(&hand, Method::POST, "/branches", json!({ "name": branch })).await;
        expected.push(row(&format!("push refs/heads/{branch}"), by_hand, by_hand));
        assert_eq!(ended(expected.len()).await, expected);
        ask(
            &hand,
            Method::POST,
            &format!("/contents/{branch}.txt"),
            json!({ "content": "x\n", "message": "more", "branch": branch }),
        )
        .await;
        expected.push(row(&format!("push refs/heads/{branch}"), by_hand, by_hand));
        assert_eq!(ended(expected.len()).await, expected);
        ask(
            &hand,
            Method::POST,
            "/pulls",
            json!({ "title": branch, "head": branch, "base": "main" }),
        )
        .await;
        let checks = format!("pull_request refs/pull/{number}/head");
        expected.push(row(&checks, by_hand, by_hand));
        if checks_first {
            assert_eq!(ended(expected.len()).await, expected);
        }
        let pull = format!("/pulls/{number}");
        let head =
            crate::common::head_of(&format!("{base}/api/v1/repos/owner/app{pull}"), &hand).await;
        ask(
            &hand,
            Method::PUT,
            &format!("{pull}/auto-merge"),
            json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
        ask(
            &owner,
            Method::POST,
            &format!("{pull}/reviews"),
            json!({ "action": "approve", "commit_id": head }),
        )
        .await;
        let started_for = checks_first.then_some(owner_id);
        expected.push(row("pull_request refs/pull/1/head", started_for, by_hand));
        expected.push(row("push refs/heads/main", started_for, by_hand));
        assert_eq!(ended(expected.len()).await, expected);
    }

    // A merge that was cut short and is found by somebody else's request later is
    // nobody's, not theirs.
    let main = crate::common::latest_commit(&base, &owner, "owner/app").await;
    state.post_push_context().spawn_for_merged_refs(
        &db,
        by_owner,
        vec![rg_core::pull_request::MergedRef {
            repo_id,
            owner: "owner".to_string(),
            repo_name: "app".to_string(),
            update: rg_git::protocol::receive_pack::RefUpdate {
                old_sha: "0".repeat(40),
                new_sha: main,
                refname: "refs/heads/main".to_string(),
                status: "ok".to_string(),
                message: String::new(),
            },
            merged_by: None,
        }],
    );
    expected.push(row("pull_request refs/pull/1/head", by_owner, None));
    expected.push(row("push refs/heads/main", by_owner, None));
    assert_eq!(ended(expected.len()).await, expected);
}
