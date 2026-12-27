//! card_c9e98b4c8bf4, card_c16a1fbbb39b: whoever approves, merges or suggests a
//! change says which commit they were looking at, and one that was replaced
//! while they read is refused. A client that does not say means the head of the
//! moment, as on GitHub; only the CI of a head, which is given the secrets of
//! the repository, is not approved without naming it.

use std::path::PathBuf;
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};

use crate::common::{
    create_initialised_repo, head_of, register_full, spawn_test_app_with_db_and_repo_root,
};

const FILE: &str = "one\ntwo\nthree\n";

/// A pull request from `feature` into `main` and somebody else to review it.
struct Fixture {
    base: String,
    author: String,
    reviewer: String,
    bare: PathBuf,
    db: rg_db::DatabaseConnection,
}

impl Fixture {
    async fn new() -> Self {
        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let (author, _) = register_full(&base, "seen_author", "seen_author@example.com").await;
        let (reviewer, _) =
            register_full(&base, "seen_reviewer", "seen_reviewer@example.com").await;
        create_initialised_repo(&base, &author, "proj").await;
        let fixture = Self {
            base,
            author,
            reviewer,
            bare: repo_root.join("seen_author/proj.git"),
            db,
        };
        let (status, body) = fixture
            .as_author(
                Method::POST,
                "/branches",
                Some(json!({ "name": "feature" })),
            )
            .await;
        assert!((200..300).contains(&status), "{body}");
        fixture.write("code.txt", FILE).await;
        let (status, body) = fixture
            .as_author(
                Method::POST,
                "/pulls",
                Some(json!({ "title": "feature", "head": "feature", "base": "main" })),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        fixture
    }

    async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .request(
                method,
                format!("{}/api/v1/repos/seen_author/proj{path}", self.base),
            )
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(json!(text)))
    }

    async fn as_author(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call(&self.author, method, path, body).await
    }

    async fn head(&self) -> String {
        let pull = format!("{}/api/v1/repos/seen_author/proj/pulls/1", self.base);
        head_of(&pull, &self.author).await
    }

    async fn state(&self) -> String {
        let (status, pr) = self.as_author(Method::GET, "/pulls/1", None).await;
        assert_eq!(status, 200, "{pr}");
        pr["state"].as_str().unwrap().to_string()
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(&self.bare))
            .unwrap();
        output
            .success()
            .then(|| output.stdout_str().trim_end().to_string())
    }

    /// Commit `content` as `path` on the head branch.
    async fn write(&self, path: &str, content: &str) {
        let blob = self.git(&["rev-parse", "--verify", "-q", &format!("feature:{path}")]);
        let (status, body) = self
            .as_author(
                Method::POST,
                &format!("/contents/{path}"),
                Some(json!({
                    "branch": "feature", "content": content, "message": path, "sha": blob,
                })),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    /// [`Self::write`], and wait until the pull request has followed.
    async fn move_head(&self, path: &str, content: &str) -> String {
        self.write(path, content).await;
        let tip = self.git(&["rev-parse", "feature"]).unwrap();
        for _ in 0..200 {
            if self.head().await == tip {
                return tip;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the pull request never moved to {tip}");
    }

    /// Everything that lets the head through, with what it says it has seen
    /// under the name each of them has for it.
    async fn every_consent(&self, seen: Option<&str>) -> Vec<(&'static str, u16, Value)> {
        let mut answers = Vec::new();
        for (what, token, method, path, field, body) in [
            (
                "approval",
                &self.reviewer,
                Method::POST,
                "/pulls/1/reviews",
                "commit_id",
                json!({ "action": "approve" }),
            ),
            (
                "CI approval",
                &self.author,
                Method::POST,
                "/pulls/1/ci-approval",
                "head_sha",
                json!({}),
            ),
            (
                "auto-merge",
                &self.author,
                Method::PUT,
                "/pulls/1/auto-merge",
                "head_sha",
                json!({ "strategy": "merge" }),
            ),
            (
                "merge queue",
                &self.author,
                Method::PUT,
                "/pulls/1/merge-queue",
                "head_sha",
                json!({ "strategy": "merge" }),
            ),
            (
                "merge",
                &self.author,
                Method::POST,
                "/pulls/1/merge",
                "head_sha",
                json!({ "strategy": "merge" }),
            ),
        ] {
            let mut body = body;
            if let Some(seen) = seen {
                body[field] = json!(seen);
            }
            let (status, answer) = self.call(token, method, path, Some(body)).await;
            answers.push((what, status, answer));
        }
        answers
    }

    async fn suggest(&self, line: i64, text: &str, seen: Option<&str>) -> (u16, Value) {
        let mut comment = json!({
            "path": "code.txt", "line": line, "side": "RIGHT",
            "body": "like this", "suggestion": text,
        });
        if let Some(seen) = seen {
            comment["commit_id"] = json!(seen);
        }
        self.call(
            &self.reviewer,
            Method::POST,
            "/pulls/1/comments",
            Some(comment),
        )
        .await
    }
}

/// The acceptance of the card: the head moves between reading and clicking.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consent_to_a_head_that_was_replaced_is_refused_everywhere() {
    let fixture = Fixture::new().await;
    let main = fixture.git(&["rev-parse", "main"]);
    let seen = fixture.head().await;
    let head = fixture.move_head("unseen.txt", "nobody read this\n").await;
    assert_ne!(seen, head);

    for (what, status, answer) in fixture.every_consent(Some(&seen)).await {
        assert_eq!(status, 409, "{what}: {answer}");
        assert_eq!(answer["error"]["reason"], "head_moved", "{what}: {answer}");
    }

    let (_, pr) = fixture.as_author(Method::GET, "/pulls/1", None).await;
    assert_eq!(pr["state"], "open", "{pr}");
    assert_eq!(pr["auto_merge_enabled"], false, "{pr}");
    assert_eq!(pr["ci_approved_sha"], Value::Null, "{pr}");
    assert_eq!(fixture.git(&["rev-parse", "main"]), main);
    let (_, reviews) = fixture
        .as_author(Method::GET, "/pulls/1/reviews", None)
        .await;
    assert!(!reviews.to_string().contains("approve"), "{reviews}");
    let (_, queue) = fixture.as_author(Method::GET, "/merge-queue", None).await;
    assert_eq!(queue, json!([]));
}

/// Half a commit id is a mistake, and not the same as saying nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abbreviated_commit_is_not_an_answer() {
    let fixture = Fixture::new().await;
    let head = fixture.head().await;

    for (what, status, answer) in fixture.every_consent(Some(&head[..12])).await {
        assert_eq!(status, 400, "{what}: {answer}");
    }
    assert_eq!(fixture.state().await, "open");
}

/// A client written for GitHub or an earlier server says nothing about what it
/// showed. Everything but the CI approval goes on working, for the head there is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consent_that_names_no_commit_is_to_the_current_head() {
    let fixture = Fixture::new().await;
    let head = fixture.move_head("more.txt", "read or not\n").await;

    // Enabled, and waiting for the approval; the queue then takes it over.
    let (status, protection) = fixture
        .as_author(
            Method::POST,
            "/branches/protection",
            Some(json!({
                "branch_name": "main", "require_pr": true,
                "require_approval": true, "required_approvals": 1,
            })),
        )
        .await;
    assert_eq!(status, 201, "{protection}");
    let strategy = || Some(json!({ "strategy": "merge" }));
    let (status, pending) = fixture
        .as_author(Method::PUT, "/pulls/1/auto-merge", strategy())
        .await;
    assert_eq!(status, 200, "{pending}");
    let (_, pr) = fixture.as_author(Method::GET, "/pulls/1", None).await;
    assert_eq!(pr["auto_merge_enabled"], true, "{pr}");
    let (status, answer) = fixture
        .as_author(Method::DELETE, "/pulls/1/auto-merge", None)
        .await;
    assert_eq!(status, 200, "{answer}");

    let (status, answer) = fixture
        .as_author(Method::POST, "/pulls/1/ci-approval", Some(json!({})))
        .await;
    assert_eq!(status, 400, "{answer}");

    let (status, review) = fixture
        .call(
            &fixture.reviewer,
            Method::POST,
            "/pulls/1/reviews",
            Some(json!({ "action": "approve" })),
        )
        .await;
    assert_eq!(status, 201, "{review}");
    assert_eq!(review["commit_id"], head.as_str());

    let (status, body) = fixture
        .as_author(
            Method::DELETE,
            &format!("/branches/protection/{}", protection["id"]),
            None,
        )
        .await;
    assert!((200..300).contains(&status), "{body}");
    let (status, merged) = fixture
        .as_author(Method::POST, "/pulls/1/merge", strategy())
        .await;
    assert_eq!(status, 200, "{merged}");
    assert_eq!(fixture.state().await, "merged");
    assert_eq!(
        fixture.git(&["rev-parse", "main^2"]).as_deref(),
        Some(head.as_str())
    );
}

/// The queue's half of the test above; alone, because it merges by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_queue_takes_a_pull_request_whose_commit_is_not_named() {
    let fixture = Fixture::new().await;
    let (status, entry) = fixture
        .as_author(
            Method::PUT,
            "/pulls/1/merge-queue",
            Some(json!({ "strategy": "merge" })),
        )
        .await;
    assert_eq!(status, 200, "{entry}");
}

/// The control: what was read is still there, under the name the diff gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consent_to_the_head_the_diff_was_read_from_is_taken() {
    let fixture = Fixture::new().await;
    fixture.move_head("more.txt", "read\n").await;
    let (status, diff) = fixture.as_author(Method::GET, "/pulls/1/diff", None).await;
    assert_eq!(status, 200, "{diff}");
    let seen = diff["head_sha"].as_str().expect("the diff names its head");
    assert_eq!(seen, fixture.head().await);

    let (status, review) = fixture
        .call(
            &fixture.reviewer,
            Method::POST,
            "/pulls/1/reviews",
            Some(json!({ "action": "approve", "commit_id": seen })),
        )
        .await;
    assert_eq!(status, 201, "{review}");
    assert_eq!(review["commit_id"], seen);
    let (status, pr) = fixture
        .as_author(
            Method::POST,
            "/pulls/1/ci-approval",
            Some(json!({ "head_sha": seen })),
        )
        .await;
    assert_eq!(status, 200, "{pr}");
    assert_eq!(pr["ci_approved_sha"], seen);
    // `sha` is what GitHub calls it.
    let (status, merged) = fixture
        .as_author(
            Method::POST,
            "/pulls/1/merge",
            Some(json!({ "strategy": "merge", "sha": seen })),
        )
        .await;
    assert_eq!(status, 200, "{merged}");
    assert_eq!(fixture.state().await, "merged");

    // What is wrong now is the state, whatever the request leaves out.
    let (status, answer) = fixture
        .as_author(
            Method::POST,
            "/pulls/1/merge",
            Some(json!({ "strategy": "merge" })),
        )
        .await;
    assert_eq!(status, 409, "{answer}");
}

/// A remark or a refusal is about the current head unless it says otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_that_approves_nothing_may_leave_the_commit_out() {
    let fixture = Fixture::new().await;
    for action in ["comment", "request_changes"] {
        let (status, review) = fixture
            .call(
                &fixture.reviewer,
                Method::POST,
                "/pulls/1/reviews",
                Some(json!({ "action": action, "body": "hm" })),
            )
            .await;
        assert_eq!(status, 201, "{action}: {review}");
        assert_eq!(review["commit_id"], fixture.head().await.as_str());
    }
}

/// A suggestion replaces lines by their number, so it is about the file whose
/// lines the reviewer counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suggestion_does_not_replace_the_line_that_took_its_place() {
    let fixture = Fixture::new().await;
    let seen = fixture.head().await;
    let moved = format!("zero\n{FILE}");
    let head = fixture.move_head("code.txt", &moved).await;

    let (status, comment) = fixture.suggest(2, "TWO", Some(&seen)).await;
    assert_eq!(status, 201, "{comment}");
    let (status, answer) = fixture
        .as_author(
            Method::POST,
            &format!("/pulls/1/comments/{}/suggestion/apply", comment["id"]),
            None,
        )
        .await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(
        fixture.git(&["show", "feature:code.txt"]).as_deref(),
        Some(moved.trim_end())
    );

    // The control: the same line of the file as it is now.
    let (status, comment) = fixture.suggest(3, "TWO", Some(&head)).await;
    assert_eq!(status, 201, "{comment}");
    let (status, answer) = fixture
        .as_author(
            Method::POST,
            &format!("/pulls/1/comments/{}/suggestion/apply", comment["id"]),
            None,
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        fixture.git(&["show", "feature:code.txt"]).as_deref(),
        Some("zero\none\nTWO\nthree")
    );
}

/// A suggestion of the line that is there already, and one that git stores as
/// that line: it keeps `$Id: … $` as `$Id$` where an attribute says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suggestion_that_changes_nothing_says_so() {
    let fixture = Fixture::new().await;
    fixture.move_head(".gitattributes", "*.txt ident\n").await;
    let head = fixture.move_head("code.txt", "one\n$Id$\n").await;

    for (text, refusal) in [
        ("$Id$", "does not change code.txt"),
        (
            "$Id: mine $",
            "the edit does not change the file, so there is nothing to commit",
        ),
    ] {
        let (status, comment) = fixture.suggest(2, text, Some(&head)).await;
        assert_eq!(status, 201, "{comment}");
        let (status, answer) = fixture
            .as_author(
                Method::POST,
                &format!("/pulls/1/comments/{}/suggestion/apply", comment["id"]),
                None,
            )
            .await;
        assert_eq!(status, 409, "{text}: {answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.ends_with(refusal), "{text}: {message}");
        assert_eq!(fixture.head().await, head, "{text}");
    }
}

/// Earlier servers wrote the head of the moment into a suggestion that came
/// without a commit, whatever file its lines had been counted in. Such a row
/// looks like any other, so it is kept to be read, and has to be made again to
/// be applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suggestion_from_before_the_upgrade_is_not_applied() {
    use sea_orm::ConnectionTrait;

    let fixture = Fixture::new().await;
    let head = fixture.head().await;
    let (status, comment) = fixture.suggest(2, "TWO", Some(&head)).await;
    assert_eq!(status, 201, "{comment}");
    let named = comment["id"].as_i64().unwrap();
    // The columns there were, as the upgrade finds them.
    let columns = "review_id, pr_id, author_id, path, line, side, body, suggestion, commit_id, \
                   created_at, updated_at";
    fixture
        .db
        .execute_unprepared(&format!(
            "INSERT INTO review_comments ({columns}) \
             SELECT {columns} FROM review_comments WHERE id = {named}"
        ))
        .await
        .unwrap();
    let old = named + 1;

    for (path, body) in [
        (format!("/pulls/1/comments/{old}/suggestion/apply"), None),
        (
            "/pulls/1/suggestions/apply".to_string(),
            Some(json!({ "comment_ids": [named, old] })),
        ),
    ] {
        let (status, answer) = fixture.as_author(Method::POST, &path, body).await;
        assert_eq!(status, 409, "{path}: {answer}");
        assert!(answer.to_string().contains("again"), "{path}: {answer}");
    }
    assert_eq!(
        fixture.git(&["show", "feature:code.txt"]).as_deref(),
        Some(FILE.trim_end())
    );
    let (status, comments) = fixture
        .as_author(Method::GET, "/pulls/1/comments", None)
        .await;
    assert_eq!(status, 200, "{comments}");
    let read = comments
        .as_array()
        .unwrap()
        .iter()
        .find(|comment| comment["id"] == old)
        .expect("it is still there");
    assert_eq!(read["body"], "like this");
    assert_eq!(read["suggestion"], "TWO");
    assert_eq!(read["commit_named"], false);

    let (status, answer) = fixture
        .as_author(
            Method::POST,
            &format!("/pulls/1/comments/{named}/suggestion/apply"),
            None,
        )
        .await;
    assert_eq!(status, 200, "the control: {answer}");
}

/// Which file's lines an older client counted, nobody knows. What it proposes is
/// kept as a remark that people can read, and that nobody can apply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suggestion_that_names_no_commit_becomes_a_remark() {
    let fixture = Fixture::new().await;
    let (status, comment) = fixture.suggest(2, "TWO\n```\nTHREE", None).await;
    assert_eq!(status, 201, "{comment}");
    assert_eq!(comment["suggestion"], Value::Null, "{comment}");
    assert_eq!(comment["line"], 2, "{comment}");
    assert_eq!(
        comment["body"], "like this\n\n````suggestion\nTWO\n```\nTHREE\n````",
        "{comment}"
    );

    let (status, answer) = fixture
        .as_author(
            Method::POST,
            &format!("/pulls/1/comments/{}/suggestion/apply", comment["id"]),
            None,
        )
        .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(
        fixture.git(&["show", "feature:code.txt"]).as_deref(),
        Some(FILE.trim_end())
    );
}
