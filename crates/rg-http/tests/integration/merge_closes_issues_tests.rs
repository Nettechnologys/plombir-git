//! card_e89af83e7919: a pull request closes the issues its description names,
//! whichever way it is merged, and the issue, the webhook and the counter of closed
//! issues say so.

use reqwest::Method;
use sea_orm::ConnectionTrait as _;
use serde_json::{json, Value};

use crate::common::{
    create_initialised_repo, head_of, register_full, spawn_test_app_with_db_and_repo_root,
};

struct Forge {
    base: String,
    http: reqwest::Client,
    owner: String,
    hand: String,
}

impl Forge {
    fn repo(&self) -> String {
        format!("{}/api/v1/repos/owner/app", self.base)
    }

    async fn ask(&self, token: &str, method: Method, url: &str, body: Value) -> Value {
        let request = self.http.request(method, url).bearer_auth(token);
        let response = request.json(&body).send().await.expect("an answer");
        let status = response.status();
        let body = response.text().await.expect("a body");
        assert!(status.is_success(), "{url}: {status} {body}");
        serde_json::from_str(&body).unwrap_or_default()
    }

    /// Open an issue and return its number.
    async fn issue(&self, title: &str) -> i64 {
        let url = format!("{}/issues", self.repo());
        let issue = self
            .ask(&self.owner, Method::POST, &url, json!({ "title": title }))
            .await;
        issue["number"].as_i64().expect("a number")
    }

    async fn read_issue(&self, number: i64) -> Value {
        let url = format!("{}/issues/{number}", self.repo());
        self.ask(&self.owner, Method::GET, &url, json!({})).await
    }

    /// Open a pull request from a new branch and return its URL and number.
    async fn pull(&self, branch: &str, base: &str, description: &str) -> (String, i64) {
        let repo = self.repo();
        self.ask(
            &self.owner,
            Method::POST,
            &format!("{repo}/contents/{branch}.txt"),
            json!({ "content": "work\n", "message": "work", "branch": branch, "from": "main" }),
        )
        .await;
        let opened = self
            .ask(
                &self.owner,
                Method::POST,
                &format!("{repo}/pulls"),
                json!({ "title": branch, "head": branch, "base": base, "body": description }),
            )
            .await;
        let number = opened["number"].as_i64().expect("a number");
        (format!("{repo}/pulls/{number}"), number)
    }

    /// Ask for the merge as the maintainer, one way or the other.
    async fn merge(&self, pull: &str, method: Method, path: &str) {
        let head = head_of(pull, &self.hand).await;
        self.ask(
            &self.hand,
            method,
            &format!("{pull}/{path}"),
            json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
    }

    async fn is_merged(&self, pull: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let row = self.ask(&self.owner, Method::GET, pull, json!({})).await;
            if row["state"] == "merged" {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "{row}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

/// The bodies of the `issue.closed` that `hook` was sent for the issue `number`,
/// once there is one.
async fn told_of(db: &rg_db::DatabaseConnection, hook: i64, number: i64) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let sent: Vec<Value> = rg_core::webhook::service::list_deliveries(db, hook)
            .await
            .expect("list the deliveries")
            .iter()
            .map(|sent| serde_json::from_str(sent.request_payload.as_deref().unwrap()).unwrap())
            .filter(|body: &Value| body["issue"]["number"] == number)
            .collect();
        if !sent.is_empty() || tokio::time::Instant::now() >= deadline {
            return sent;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_closes_its_issues_whichever_way_it_is_asked_for() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "owner", "owner@example.com").await;
    let (hand, hand_id) = register_full(&base, "hand", "hand@example.com").await;
    create_initialised_repo(&base, &owner, "app").await;
    let forge = Forge {
        base,
        http: reqwest::Client::new(),
        owner,
        hand,
    };
    let repo = forge.repo();
    forge
        .ask(
            &forge.owner,
            Method::POST,
            &format!("{repo}/collaborators"),
            json!({ "user_id": hand_id, "permission": "write" }),
        )
        .await;
    // Nobody is there to take it: the delivery is written down all the same.
    let hook = forge
        .ask(
            &forge.owner,
            Method::POST,
            &format!("{repo}/hooks"),
            json!({
                "url": "https://hooks.example.invalid/closed",
                "events": ["issue.closed"],
            }),
        )
        .await["id"]
        .as_i64()
        .expect("a hook");

    for (branch, method, path) in [
        ("button", Method::POST, "merge"),
        ("auto", Method::PUT, "auto-merge"),
        ("queue", Method::PUT, "merge-queue"),
    ] {
        let issue = forge.issue(branch).await;
        let bystander = forge.issue("another one").await;
        let description = format!("Closes #{issue}, see #{bystander}, `fixes #{bystander}`.");
        let (pull, number) = forge.pull(branch, "main", &description).await;
        assert!(forge.read_issue(issue).await["closed_by_pull_number"].is_null());

        forge.merge(&pull, method, path).await;
        forge.is_merged(&pull).await;

        let closed = forge.read_issue(issue).await;
        assert_eq!(closed["state"], "closed", "{path}");
        assert_eq!(closed["closed_by_pull_number"], number, "{path}");
        assert!(!closed["closed_at"].is_null(), "{path}");
        assert_eq!(forge.read_issue(bystander).await["state"], "open", "{path}");
        let sent = told_of(&db, hook, issue).await;
        assert_eq!(sent.len(), 1, "{path}: {sent:?}");
        assert_eq!(
            sent[0]["sender"],
            json!({ "id": hand_id, "login": "hand" }),
            "{path}"
        );
        assert_eq!(sent[0]["issue"]["title"], branch, "{path}");

        // The list says it too, and an issue that is open again does not.
        let listed = forge
            .ask(
                &forge.owner,
                Method::GET,
                &format!("{repo}/issues?state=closed"),
                json!({}),
            )
            .await;
        assert_eq!(listed["data"][0]["closed_by_pull_number"], number, "{path}");
        let opened = forge
            .ask(
                &forge.owner,
                Method::PATCH,
                &format!("{repo}/issues/{issue}"),
                json!({ "state": "open" }),
            )
            .await;
        assert_eq!(opened["state"], "open", "{path}");
        assert!(opened.get("closed_by_pull_number").is_none(), "{path}");
    }

    // Into another branch than the default one.
    let issue = forge.issue("not yet").await;
    forge
        .ask(
            &forge.owner,
            Method::POST,
            &format!("{repo}/contents/release.txt"),
            json!({ "content": "r\n", "message": "r", "branch": "release", "from": "main" }),
        )
        .await;
    let (pull, _) = forge
        .pull("side", "release", &format!("Fixes #{issue}"))
        .await;
    forge.merge(&pull, Method::POST, "merge").await;
    forge.is_merged(&pull).await;
    assert_eq!(forge.read_issue(issue).await["state"], "open");

    // A merge that somebody else had to finish is nobody's any more.
    let (pull, number) = forge.pull("cut", "main", &format!("Fixes #{issue}")).await;
    db.execute_unprepared(
        "CREATE TRIGGER outage BEFORE UPDATE ON pull_requests WHEN new.state = 'merged' \
         BEGIN SELECT RAISE(ABORT, 'out of order'); END",
    )
    .await
    .unwrap();
    forge.merge(&pull, Method::POST, "merge").await;
    assert_eq!(forge.read_issue(issue).await["state"], "open");
    db.execute_unprepared("DROP TRIGGER outage").await.unwrap();
    rg_core::pull_request::settle_stale_merges(&db, &repo_root, None)
        .await
        .expect("finish the merge");
    let closed = forge.read_issue(issue).await;
    assert_eq!(closed["closed_by_pull_number"], number);
    let sent = told_of(&db, hook, issue).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0]["sender"].is_null(), "{sent:?}");

    // What an earlier version leaves when it opens the issue, and a pull request of
    // another repository: neither is what closed this one.
    let write = |what: String| {
        let db = db.clone();
        async move {
            let done = db.execute_unprepared(&what).await.unwrap();
            assert_eq!(done.rows_affected(), 1, "{what}");
        }
    };
    write(format!(
        "UPDATE issues SET state = 'open' WHERE number = {issue}"
    ))
    .await;
    let opened = forge.read_issue(issue).await;
    assert!(opened.get("closed_by_pull_number").is_none(), "{opened}");
    write(format!(
        "UPDATE issues SET state = 'closed' WHERE number = {issue}"
    ))
    .await;
    assert_eq!(
        forge.read_issue(issue).await["closed_by_pull_number"],
        number
    );
    create_initialised_repo(&forge.base, &forge.owner, "other").await;
    write(format!(
        "UPDATE pull_requests SET repo_id = (SELECT id FROM repositories WHERE name = 'other') \
         WHERE number = {number}"
    ))
    .await;
    let closed = forge.read_issue(issue).await;
    assert_eq!(closed["state"], "closed");
    assert!(closed.get("closed_by_pull_number").is_none(), "{closed}");
}
