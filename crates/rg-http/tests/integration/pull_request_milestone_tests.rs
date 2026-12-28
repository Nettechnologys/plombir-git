//! `milestone_id` of `POST …/pulls` and `PATCH …/pulls/{number}` (issue #145).
//!
//! It is written as on an issue: an absent key leaves the milestone alone,
//! `null` takes the pull request out of it, a number puts it in. Whoever names
//! the key needs write access to the repository the pull request goes into,
//! which its author may not have.

use reqwest::Method;
use sea_orm::EntityTrait;
use serde_json::{json, Value};

use crate::common::{
    create_initialised_repo, insert_pull_request, register_full,
    spawn_test_app_with_db_and_repo_root,
};

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    repo_root: std::path::PathBuf,
    repo_id: i64,
    /// Owns `plan/app`, and `plan/other` next to it.
    owner: String,
    /// Reads `plan/app` as everybody does; owns pull request 1 of it.
    outsider: String,
    outsider_id: i64,
    /// Two milestones of `plan/app`, the second one closed, and one of
    /// `plan/other`.
    first: i64,
    closed: i64,
    foreign: i64,
}

impl Fixture {
    async fn create() -> Self {
        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let (owner, _) = register_full(&base, "plan", "plan@example.com").await;
        let (outsider, outsider_id) =
            register_full(&base, "outsider", "outsider@example.com").await;
        let repo_id = create_initialised_repo(&base, &owner, "app").await;
        create_initialised_repo(&base, &owner, "other").await;
        let mut fixture = Self {
            base,
            db,
            repo_root,
            repo_id,
            owner,
            outsider,
            outsider_id,
            first: 0,
            closed: 0,
            foreign: 0,
        };
        fixture.first = fixture.new_milestone("app", "1.0").await;
        fixture.closed = fixture.new_milestone("app", "0.9").await;
        fixture.foreign = fixture.new_milestone("other", "1.0").await;
        let (status, body) = fixture
            .call(
                Method::PATCH,
                &format!("app/milestones/{}", fixture.closed),
                &fixture.owner,
                json!({ "state": "closed" }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        fixture
    }

    async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (u16, Value) {
        let response = reqwest::Client::new()
            .request(method, format!("{}/api/v1/repos/plan/{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        let mut body: Value = serde_json::from_str(&text).unwrap_or(json!(text));
        // Another one in every answer, and two of them are compared here.
        if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
            error.remove("request_id");
        }
        (status, body)
    }

    async fn new_milestone(&self, repo: &str, title: &str) -> i64 {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("{repo}/milestones"),
                &self.owner,
                json!({ "title": title }),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        body["id"].as_i64().unwrap()
    }

    /// A branch of `plan/app` with a commit of its own.
    async fn branch(&self, name: &str) {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("app/contents/{name}.txt"),
                &self.owner,
                json!({ "content": "x\n", "message": name, "branch": name, "from": "main" }),
            )
            .await;
        assert!(status == 200 || status == 201, "{status}: {body}");
    }

    async fn patch(&self, number: i64, token: &str, body: Value) -> (u16, Value) {
        self.call(Method::PATCH, &format!("app/pulls/{number}"), token, body)
            .await
    }

    /// The milestone and the title a reader is shown.
    async fn shown(&self, number: i64) -> (Option<i64>, String) {
        let (status, body) = self
            .call(
                Method::GET,
                &format!("app/pulls/{number}"),
                &self.owner,
                json!(null),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        (
            body["milestone_id"].as_i64(),
            body["title"].as_str().unwrap().to_string(),
        )
    }

    async fn pull_requests(&self) -> usize {
        rg_db::entities::pull_request::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    /// The refs that keep commits of pull requests.
    fn held(&self) -> String {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(
                &["for-each-ref", "refs/plombir"],
                Some(&self.repo_root.join("plan/app.git")),
            )
            .expect("run git")
            .stdout_str()
            .to_string()
    }
}

fn opened(head: &str, more: Value) -> Value {
    let mut body = json!({ "title": head, "head": head, "base": "main" });
    for (key, value) in more.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_puts_a_pull_request_into_a_milestone_and_takes_it_out() {
    let f = Fixture::create().await;
    for (head, more, into) in [
        ("none", json!({}), None),
        ("null", json!({ "milestone_id": null }), None),
        ("open", json!({ "milestone_id": f.first }), Some(f.first)),
        (
            "closed",
            json!({ "milestone_id": f.closed }),
            Some(f.closed),
        ),
    ] {
        f.branch(head).await;
        let (status, body) = f
            .call(Method::POST, "app/pulls", &f.owner, opened(head, more))
            .await;
        assert_eq!(status, 201, "{head}: {body}");
        assert_eq!(body["milestone_id"].as_i64(), into, "{head}: {body}");
        let number = body["number"].as_i64().unwrap();
        assert_eq!(f.shown(number).await.0, into, "{head}");
    }

    let into = |milestone: i64| json!({ "milestone_id": milestone });
    for (change, then) in [
        (into(f.first), Some(f.first)),
        (into(f.closed), Some(f.closed)),
        // Not named, it stays.
        (json!({ "title": "Renamed" }), Some(f.closed)),
        (json!({ "milestone_id": null }), None),
        (json!({ "milestone_id": null }), None),
        (into(f.first), Some(f.first)),
        // Closed, and on a closed one.
        (json!({ "state": "closed" }), Some(f.first)),
        (into(f.closed), Some(f.closed)),
        (
            json!({ "state": "open", "milestone_id": f.first }),
            Some(f.first),
        ),
    ] {
        let (status, body) = f.patch(1, &f.owner, change.clone()).await;
        assert_eq!(status, 200, "{change}: {body}");
        assert_eq!(body["milestone_id"].as_i64(), then, "{change}: {body}");
        assert_eq!(
            f.shown(1).await,
            (then, body["title"].as_str().unwrap().into())
        );
    }
    assert_eq!(f.shown(1).await.1, "Renamed");

    // Through the MCP tool as well.
    f.branch("tool").await;
    let answer: Value = reqwest::Client::new()
        .post(format!("{}/api/v1/mcp", f.base))
        .bearer_auth(&f.owner)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "create_pr", "arguments": {
                "owner": "plan", "repo": "app", "title": "t", "head": "tool", "base": "main",
                "milestone_id": f.first,
            }},
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer["result"]["isError"], false, "{answer}");
    assert_eq!(f.shown(5).await.0, Some(f.first));

    // A merged one is still planned work that was done.
    let head = crate::common::head_of(
        &format!("{}/api/v1/repos/plan/app/pulls/1", f.base),
        &f.owner,
    )
    .await;
    let (status, body) = f
        .call(
            Method::POST,
            "app/pulls/1/merge",
            &f.owner,
            json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = f.patch(1, &f.owner, into(f.closed)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.shown(1).await.0, Some(f.closed));
}

/// The author of a pull request may edit it without write access, but not its
/// milestone: whatever the value is, and with nothing else of the request done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn naming_the_milestone_takes_write_access() {
    let f = Fixture::create().await;
    insert_pull_request(&f.db, f.repo_id, f.outsider_id, 1).await;
    let (status, body) = f
        .patch(1, &f.owner, json!({ "milestone_id": f.first }))
        .await;
    assert_eq!(status, 200, "{body}");
    f.branch("topic").await;

    let mut answers = Vec::new();
    for milestone in [
        json!(null),
        json!(f.first),
        json!(f.closed),
        json!(f.foreign),
        json!(9_999_999),
    ] {
        let change = json!({ "title": "Mine", "milestone_id": milestone });
        answers.push(f.patch(1, &f.outsider, change).await);
        let more = json!({ "milestone_id": milestone });
        answers.push(
            f.call(
                Method::POST,
                "app/pulls",
                &f.outsider,
                opened("topic", more),
            )
            .await,
        );
    }
    for answer in &answers {
        assert_eq!(answer.0, 403, "{answer:?}");
        assert_eq!(answer, &answers[0], "the value must not show in the answer");
    }
    assert_eq!(f.shown(1).await, (Some(f.first), "A row alone".to_string()));
    assert_eq!(f.pull_requests().await, 1);

    // Without the key both go on as before.
    let (status, body) = f.patch(1, &f.outsider, json!({ "title": "Mine" })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.shown(1).await, (Some(f.first), "Mine".to_string()));
    let (status, body) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.outsider,
            opened("topic", json!({})),
        )
        .await;
    assert_eq!(status, 201, "{body}");
}

/// The milestone of another repository answers as one that does not exist, and
/// neither leaves anything of the request behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_milestone_of_another_repository_is_not_found() {
    let f = Fixture::create().await;
    f.branch("topic").await;
    f.branch("next").await;
    let (status, body) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("topic", json!({ "milestone_id": f.first })),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let held = f.held();
    assert!(!held.is_empty(), "the head of a pull request is held");

    let mut answers = Vec::new();
    for milestone in [f.foreign, 9_999_999] {
        let change = json!({ "title": "Moved", "state": "closed", "milestone_id": milestone });
        answers.push(f.patch(1, &f.owner, change).await);
        let more = json!({ "milestone_id": milestone });
        answers.push(
            f.call(Method::POST, "app/pulls", &f.owner, opened("next", more))
                .await,
        );
    }
    for answer in &answers {
        assert_eq!(answer.0, 404, "{answer:?}");
        assert_eq!(answer, &answers[0], "the two must not be told apart");
    }
    assert_eq!(f.shown(1).await, (Some(f.first), "topic".to_string()));
    assert_eq!(f.pull_requests().await, 1);
    assert_eq!(f.held(), held);
}
