//! Pull request labels (`card_0c40fd9712de`):
//! - Stored in `pr_labels`, never written to legacy `pull_requests.labels` or
//!   deprecated `pull_requests.reviewer_id`.
//! - `POST …/pulls` and `PATCH …/pulls/{number}` require write access to the
//!   base repository (403 before lookup), return 404 for unknown/foreign labels
//!   with full transaction rollback, leave labels untouched when the key is
//!   absent, and clear all labels on `[]`.
//! - `GET …/pulls` supports repeated `?label=` (AND, winning over legacy
//!   `?labels=a,b`) combined with `state`, `milestone_id`, and exact pagination.
//! - Label rename/delete, PR delete, repo transfer, fork PRs, `pull_request.labeled`
//!   webhooks, MCP `create_pr`/`update_pr`, and OpenAPI `reviewer_id` deprecation.

use std::collections::BTreeSet;

use reqwest::Method;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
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
    owner: String,
    outsider: String,
    outsider_id: i64,
    bug_id: i64,
    urgent_id: i64,
    comma_id: i64,
    docs_id: i64,
    milestone_id: i64,
}

impl Fixture {
    async fn create() -> Self {
        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let (owner, _) = register_full(&base, "labowner", "labowner@example.com").await;
        let (outsider, outsider_id) = register_full(&base, "labout", "labout@example.com").await;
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
            bug_id: 0,
            urgent_id: 0,
            comma_id: 0,
            docs_id: 0,
            milestone_id: 0,
        };
        fixture.bug_id = fixture.new_label("app", "bug", "#d73a4a").await;
        fixture.urgent_id = fixture.new_label("app", "urgent", "#e99695").await;
        fixture.comma_id = fixture.new_label("app", "release, urgent", "#0075ca").await;
        fixture.docs_id = fixture.new_label("app", "docs", "#0e8a16").await;
        fixture.new_label("other", "foreign-only", "#5319e7").await;
        fixture.milestone_id = fixture.new_milestone("app", "v1.0").await;
        fixture
    }

    async fn call_raw(
        &self,
        method: Method,
        full_path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .request(method, format!("{}{full_path}", self.base))
            .bearer_auth(token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let response = req.send().await.expect("HTTP request");
        let status = response.status().as_u16();
        let text = response.text().await.expect("HTTP body");
        let mut parsed: Value = serde_json::from_str(&text).unwrap_or(json!(text));
        if let Some(error) = parsed.get_mut("error").and_then(Value::as_object_mut) {
            error.remove("request_id");
        }
        (status, parsed)
    }

    async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (u16, Value) {
        self.call_raw(
            method,
            &format!("/api/v1/repos/labowner/{path}"),
            token,
            Some(body),
        )
        .await
    }

    async fn get(&self, path: &str, token: &str) -> (u16, Value) {
        self.call_raw(
            Method::GET,
            &format!("/api/v1/repos/labowner/{path}"),
            token,
            None,
        )
        .await
    }

    async fn new_label(&self, repo: &str, name: &str, color: &str) -> i64 {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("{repo}/labels"),
                &self.owner,
                json!({ "name": name, "color": color }),
            )
            .await;
        assert_eq!(status, 201, "create label {name}: {body}");
        body["id"].as_i64().expect("label id")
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
        assert_eq!(status, 201, "create milestone {title}: {body}");
        body["id"].as_i64().expect("milestone id")
    }

    async fn branch(&self, repo_path: &str, token: &str, name: &str) {
        let (status, body) = self
            .call_raw(
                Method::POST,
                &format!("/api/v1/repos/{repo_path}/contents/{name}.txt"),
                token,
                Some(json!({
                    "content": format!("{name}\n"),
                    "message": name,
                    "branch": name,
                    "from": "main",
                })),
            )
            .await;
        assert!(status == 200 || status == 201, "{status}: {body}");
    }

    async fn patch(&self, number: i64, token: &str, body: Value) -> (u16, Value) {
        self.call(Method::PATCH, &format!("app/pulls/{number}"), token, body)
            .await
    }

    async fn pr(&self, number: i64) -> Value {
        let (status, body) = self.get(&format!("app/pulls/{number}"), &self.owner).await;
        assert_eq!(status, 200, "{body}");
        body
    }

    async fn pull_requests(&self) -> usize {
        rg_db::entities::pull_request::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    fn held(&self) -> String {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(
                &["for-each-ref", "refs/plombir"],
                Some(&self.repo_root.join("labowner/app.git")),
            )
            .expect("run git")
            .stdout_str()
            .to_string()
    }
}

fn parse_labels(body: &Value) -> Vec<String> {
    match &body["labels"] {
        Value::Null => Vec::new(),
        Value::String(raw) => serde_json::from_str(raw).expect("JSON array string"),
        other => panic!("unexpected labels wire value: {other}"),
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
async fn a_writer_sets_replaces_clears_and_filters_pull_request_labels() {
    let f = Fixture::create().await;
    for b in ["pr-none", "pr-bug", "pr-both", "pr-comma"] {
        f.branch("labowner/app", &f.owner, b).await;
    }

    // 1) POST without `labels` -> null; with `[]` -> null; with duplicates -> deduped.
    let (s, b1) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("pr-none", json!({})),
        )
        .await;
    assert_eq!(s, 201, "{b1}");
    assert_eq!(b1["labels"], Value::Null);
    assert_eq!(b1["reviewer_id"], Value::Null);

    let (s, b2) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened(
                "pr-bug",
                json!({ "labels": ["bug", "bug"], "milestone_id": f.milestone_id }),
            ),
        )
        .await;
    assert_eq!(s, 201, "{b2}");
    assert_eq!(parse_labels(&b2), vec!["bug"]);

    let (s, b3) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened(
                "pr-both",
                json!({ "labels": ["bug", "urgent"], "milestone_id": f.milestone_id }),
            ),
        )
        .await;
    assert_eq!(s, 201, "{b3}");
    assert_eq!(parse_labels(&b3), vec!["bug", "urgent"]);

    let (s, b4) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("pr-comma", json!({ "labels": ["release, urgent"] })),
        )
        .await;
    assert_eq!(s, 201, "{b4}");
    assert_eq!(parse_labels(&b4), vec!["release, urgent"]);

    // Legacy `pull_requests.labels` and `reviewer_id` columns remain NULL on disk.
    let db_pr2 = rg_db::entities::pull_request::Entity::find_by_id(b2["id"].as_i64().unwrap())
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db_pr2.labels, None,
        "legacy pull_requests.labels must never be written"
    );
    assert_eq!(
        db_pr2.reviewer_id, None,
        "legacy pull_requests.reviewer_id must never be written"
    );

    // 2) List filters: single `?label=`, repeated `?label=a&label=b`, comma in name,
    //    `?label=` wins over `?labels=`, legacy `?labels=a,b`, combined with
    //    `milestone_id` + `state` + pagination `total`, and unknown label -> 400.
    let numbers = |body: &Value| -> Vec<i64> {
        let mut nums: Vec<i64> = body["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|pr| pr["number"].as_i64().unwrap())
            .collect();
        nums.sort_unstable();
        nums
    };

    let (s, list) = f.get("app/pulls?label=bug", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(numbers(&list), vec![2, 3]);
    assert_eq!(list["pagination"]["total"], 2);

    let (s, list) = f.get("app/pulls?label=bug&label=urgent", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(numbers(&list), vec![3]);
    assert_eq!(list["pagination"]["total"], 1);

    // Label containing a comma is matched cleanly via repeated `?label=`.
    let (s, list) = f.get("app/pulls?label=release%2C%20urgent", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(numbers(&list), vec![4]);

    // Repeated `?label=` wins over legacy `?labels=`.
    let (s, list) = f.get("app/pulls?label=docs&labels=bug", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert!(numbers(&list).is_empty());
    assert_eq!(list["pagination"]["total"], 0);

    // Legacy `?labels=bug,urgent` still works when `?label=` is absent.
    let (s, list) = f.get("app/pulls?labels=bug,urgent", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(numbers(&list), vec![3]);

    // Combined with `milestone_id`, `state`, and pagination.
    let (s, list) = f
        .get(
            &format!(
                "app/pulls?state=open&milestone_id={}&label=bug&per_page=1&page=1",
                f.milestone_id
            ),
            &f.owner,
        )
        .await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["pagination"]["total"], 2);
    assert_eq!(list["pagination"]["total_pages"], 2);

    // Unknown label filter returns 400 (same as issues).
    let (s, err) = f.get("app/pulls?label=does-not-exist", &f.owner).await;
    assert_eq!(s, 400, "{err}");

    // 3) PATCH: absent key leaves labels intact; replace updates; `[]` clears all;
    //    works on closed and merged PRs as well.
    let (s, patched) = f.patch(2, &f.owner, json!({ "title": "Renamed" })).await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(parse_labels(&patched), vec!["bug"]);

    let (s, patched) = f.patch(2, &f.owner, json!({ "labels": ["docs"] })).await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(parse_labels(&patched), vec!["docs"]);

    let (s, patched) = f.patch(2, &f.owner, json!({ "labels": [] })).await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(patched["labels"], Value::Null);
    assert_eq!(f.pr(2).await["labels"], Value::Null);

    // Closed PR can still have its labels changed.
    let (s, _) = f.patch(2, &f.owner, json!({ "state": "closed" })).await;
    assert_eq!(s, 200);
    let (s, patched) = f.patch(2, &f.owner, json!({ "labels": ["bug"] })).await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(parse_labels(&patched), vec!["bug"]);

    // Merged PR can still have its labels changed.
    let head = crate::common::head_of(
        &format!("{}/api/v1/repos/labowner/app/pulls/1", f.base),
        &f.owner,
    )
    .await;
    let (s, m) = f
        .call(
            Method::POST,
            "app/pulls/1/merge",
            &f.owner,
            json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
    assert_eq!(s, 200, "{m}");
    let (s, patched) = f.patch(1, &f.owner, json!({ "labels": ["urgent"] })).await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(parse_labels(&patched), vec!["urgent"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn naming_pull_request_labels_requires_write_access_before_lookup() {
    let f = Fixture::create().await;
    insert_pull_request(&f.db, f.repo_id, f.outsider_id, 1).await;
    let (s, body) = f.patch(1, &f.owner, json!({ "labels": ["bug"] })).await;
    assert_eq!(s, 200, "{body}");
    f.branch("labowner/app", &f.owner, "topic").await;

    let mut answers = Vec::new();
    for labels in [
        json!([]),
        json!(["bug"]),
        json!(["foreign-only"]),
        json!(["no-such-label"]),
    ] {
        answers.push(
            f.patch(
                1,
                &f.outsider,
                json!({ "title": "Hijack", "labels": labels }),
            )
            .await,
        );
        answers.push(
            f.call(
                Method::POST,
                "app/pulls",
                &f.outsider,
                opened("topic", json!({ "labels": labels })),
            )
            .await,
        );
    }
    for answer in &answers {
        assert_eq!(answer.0, 403, "{answer:?}");
        assert_eq!(
            answer, &answers[0],
            "403 must arrive before lookup with identical body"
        );
    }
    assert_eq!(parse_labels(&f.pr(1).await), vec!["bug"]);
    assert_eq!(f.pr(1).await["title"], "A row alone");
    assert_eq!(f.pull_requests().await, 1);

    // Without the `labels` key, both editing own PR and opening a PR work as before.
    let (s, body) = f.patch(1, &f.outsider, json!({ "title": "Mine" })).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(parse_labels(&f.pr(1).await), vec!["bug"]);
    let (s, body) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.outsider,
            opened("topic", json!({})),
        )
        .await;
    assert_eq!(s, 201, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_or_foreign_pull_request_labels_return_404_and_roll_back_atomically() {
    let f = Fixture::create().await;
    f.branch("labowner/app", &f.owner, "one").await;
    f.branch("labowner/app", &f.owner, "two").await;

    let (s, created) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("one", json!({ "labels": ["bug"] })),
        )
        .await;
    assert_eq!(s, 201, "{created}");
    let held = f.held();
    assert!(!held.is_empty());

    let mut answers = Vec::new();
    for bad in ["foreign-only", "no-such-label"] {
        // PATCH combines title + milestone + labels: invalid label must roll back ALL of them.
        answers.push(
            f.patch(
                1,
                &f.owner,
                json!({
                    "title": "ShouldNotStick",
                    "milestone_id": f.milestone_id,
                    "labels": ["bug", bad],
                }),
            )
            .await,
        );
        answers.push(
            f.call(
                Method::POST,
                "app/pulls",
                &f.owner,
                opened("two", json!({ "labels": [bad] })),
            )
            .await,
        );
    }
    for answer in &answers {
        assert_eq!(answer.0, 404, "{answer:?}");
    }
    let pr1 = f.pr(1).await;
    assert_eq!(pr1["title"], "one");
    assert_eq!(pr1["milestone_id"], Value::Null);
    assert_eq!(parse_labels(&pr1), vec!["bug"]);
    assert_eq!(f.pull_requests().await, 1);
    assert_eq!(f.held(), held, "failed POST must leave no held ref behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renaming_and_deleting_labels_and_prs_keep_pr_labels_in_sync() {
    let f = Fixture::create().await;
    f.branch("labowner/app", &f.owner, "sync").await;
    let (s, created) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("sync", json!({ "labels": ["bug", "urgent"] })),
        )
        .await;
    assert_eq!(s, 201, "{created}");
    let pr_id = created["id"].as_i64().unwrap();

    // Rename `bug` -> `defect`.
    let (s, renamed) = f
        .call(
            Method::PATCH,
            &format!("app/labels/{}", f.bug_id),
            &f.owner,
            json!({ "name": "defect" }),
        )
        .await;
    assert_eq!(s, 200, "{renamed}");
    let shown: BTreeSet<String> = parse_labels(&f.pr(1).await).into_iter().collect();
    assert_eq!(
        shown,
        BTreeSet::from(["defect".to_string(), "urgent".to_string()])
    );
    let (s, list) = f.get("app/pulls?label=defect", &f.owner).await;
    assert_eq!(s, 200, "{list}");
    assert_eq!(list["pagination"]["total"], 1);

    // Delete `defect` -> vanishes from PR and `pr_labels`.
    let (s, _) = f
        .call_raw(
            Method::DELETE,
            &format!("/api/v1/repos/labowner/app/labels/{}", f.bug_id),
            &f.owner,
            None,
        )
        .await;
    assert_eq!(s, 204);
    assert_eq!(parse_labels(&f.pr(1).await), vec!["urgent"]);
    let remaining_links = rg_db::entities::pr_label::Entity::find()
        .filter(rg_db::entities::pr_label::Column::PrId.eq(pr_id))
        .count(&f.db)
        .await
        .unwrap();
    assert_eq!(remaining_links, 1);

    // Delete PR -> deletes remaining `pr_labels` rows.
    let (s, _) = f
        .call_raw(
            Method::DELETE,
            "/api/v1/repos/labowner/app/pulls/1",
            &f.owner,
            None,
        )
        .await;
    assert_eq!(s, 204);
    let after_pr_delete = rg_db::entities::pr_label::Entity::find()
        .filter(rg_db::entities::pr_label::Column::PrId.eq(pr_id))
        .count(&f.db)
        .await
        .unwrap();
    assert_eq!(after_pr_delete, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_request_labeled_webhook_fires_only_for_newly_added_labels() {
    let f = Fixture::create().await;
    f.branch("labowner/app", &f.owner, "hooked").await;

    let (s, hook) = f
        .call(
            Method::POST,
            "app/hooks",
            &f.owner,
            json!({
                "url": "https://hooks.example.invalid/pr-labels",
                "events": ["pull_request.labeled"],
            }),
        )
        .await;
    assert_eq!(s, 201, "{hook}");
    let hook_id = hook["id"].as_i64().unwrap();

    let (s, _) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("hooked", json!({})),
        )
        .await;
    assert_eq!(s, 201);

    // Add `bug` -> fires 1 delivery with `[bug_id]`.
    let (s, _) = f.patch(1, &f.owner, json!({ "labels": ["bug"] })).await;
    assert_eq!(s, 200);

    let wait_deliveries = |expected: usize| {
        let db = f.db.clone();
        async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let rows = rg_core::webhook::service::list_deliveries(&db, hook_id)
                    .await
                    .expect("list deliveries");
                if rows.len() >= expected {
                    return rows;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "expected {expected} webhook deliveries, got {}",
                    rows.len()
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    };

    let d1 = wait_deliveries(1).await;
    let payload1: Value = serde_json::from_str(d1[0].request_payload.as_deref().unwrap()).unwrap();
    assert_eq!(d1[0].event, "pull_request.labeled");
    assert_eq!(payload1["label_ids"], json!([f.bug_id]));

    // Re-sending the same label or clearing labels must NOT fire `pull_request.labeled`.
    let (s, _) = f.patch(1, &f.owner, json!({ "labels": ["bug"] })).await;
    assert_eq!(s, 200);
    let (s, _) = f.patch(1, &f.owner, json!({ "labels": [] })).await;
    assert_eq!(s, 200);

    // Adding `bug` + `urgent`, then adding only `docs` -> total 3 deliveries.
    let (s, _) = f
        .patch(1, &f.owner, json!({ "labels": ["bug", "urgent"] }))
        .await;
    assert_eq!(s, 200);
    let (s, _) = f
        .patch(1, &f.owner, json!({ "labels": ["bug", "urgent", "docs"] }))
        .await;
    assert_eq!(s, 200);

    let all = wait_deliveries(3).await;
    // Give any stray background task a moment to make sure no extra delivery was queued.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let final_rows = rg_core::webhook::service::list_deliveries(&f.db, hook_id)
        .await
        .unwrap();
    assert_eq!(
        final_rows.len(),
        3,
        "unexpected extra deliveries: {final_rows:?}"
    );

    let mut payloads: Vec<Value> = all
        .iter()
        .map(|d| serde_json::from_str(d.request_payload.as_deref().unwrap()).unwrap())
        .collect();
    // list_deliveries orders newest first.
    payloads.reverse();
    assert_eq!(payloads[0]["label_ids"], json!([f.bug_id]));
    let second_ids: BTreeSet<i64> = payloads[1]["label_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert_eq!(second_ids, BTreeSet::from([f.bug_id, f.urgent_id]));
    assert_eq!(payloads[2]["label_ids"], json!([f.docs_id]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repo_transfer_preserves_pr_labels_and_fork_pr_uses_base_repo_labels_and_rights() {
    let f = Fixture::create().await;
    f.branch("labowner/app", &f.owner, "carry").await;
    let (s, _) = f
        .call(
            Method::POST,
            "app/pulls",
            &f.owner,
            opened("carry", json!({ "labels": ["bug"] })),
        )
        .await;
    assert_eq!(s, 201);

    // 1) Transfer `labowner/app` to org `laborg` -> PR labels survive and filter works.
    let (s, org) = f
        .call_raw(
            Method::POST,
            "/api/v1/orgs",
            &f.owner,
            Some(json!({ "name": "laborg", "visibility": "public" })),
        )
        .await;
    assert_eq!(s, 201, "{org}");
    let (s, xfer) = f
        .call(
            Method::POST,
            "app/transfer",
            &f.owner,
            json!({ "new_owner": "laborg" }),
        )
        .await;
    assert_eq!(s, 200, "{xfer}");

    let (s, moved_pr) = f
        .call_raw(
            Method::GET,
            "/api/v1/repos/laborg/app/pulls/1",
            &f.owner,
            None,
        )
        .await;
    assert_eq!(s, 200, "{moved_pr}");
    assert_eq!(parse_labels(&moved_pr), vec!["bug"]);

    let (s, moved_list) = f
        .call_raw(
            Method::GET,
            "/api/v1/repos/laborg/app/pulls?label=bug",
            &f.owner,
            None,
        )
        .await;
    assert_eq!(s, 200, "{moved_list}");
    assert_eq!(moved_list["pagination"]["total"], 1);

    // 2) Fork `laborg/app` to `labout/app`.
    let (s, forked) = f
        .call_raw(
            Method::POST,
            "/api/v1/repos/laborg/app/fork",
            &f.outsider,
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 201, "{forked}");

    // Fork does not copy PRs from base.
    let (s, fork_prs) = f
        .call_raw(
            Method::GET,
            "/api/v1/repos/labout/app/pulls",
            &f.outsider,
            None,
        )
        .await;
    assert_eq!(s, 200, "{fork_prs}");
    assert_eq!(fork_prs["pagination"]["total"], 0);

    // Add a branch and a fork-only label in `labout/app`.
    f.branch("labout/app", &f.outsider, "fork-feat").await;
    let (s, fork_label) = f
        .call_raw(
            Method::POST,
            "/api/v1/repos/labout/app/labels",
            &f.outsider,
            Some(json!({ "name": "fork-only", "color": "#123456" })),
        )
        .await;
    assert_eq!(s, 201, "{fork_label}");

    // Outsider cannot attach base labels when opening a fork PR (403 before lookup).
    let (s, denied) = f
        .call_raw(
            Method::POST,
            "/api/v1/repos/laborg/app/pulls",
            &f.outsider,
            Some(json!({
                "title": "From fork",
                "head": "labout:fork-feat",
                "base": "main",
                "labels": ["bug"],
            })),
        )
        .await;
    assert_eq!(s, 403, "{denied}");

    // Base writer cannot use a label that exists only on the fork (404).
    let (s, missing) = f
        .call_raw(
            Method::POST,
            "/api/v1/repos/laborg/app/pulls",
            &f.owner,
            Some(json!({
                "title": "From fork with fork label",
                "head": "labout:fork-feat",
                "base": "main",
                "labels": ["fork-only"],
            })),
        )
        .await;
    assert_eq!(s, 404, "{missing}");

    // Base writer opening the fork PR with a base-repo label succeeds.
    let (s, created_fork_pr) = f
        .call_raw(
            Method::POST,
            "/api/v1/repos/laborg/app/pulls",
            &f.owner,
            Some(json!({
                "title": "From fork with base label",
                "head": "labout:fork-feat",
                "base": "main",
                "labels": ["bug"],
            })),
        )
        .await;
    assert_eq!(s, 201, "{created_fork_pr}");
    assert_eq!(parse_labels(&created_fork_pr), vec!["bug"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_create_pr_and_update_pr_manage_labels_and_openapi_deprecates_reviewer_id() {
    let f = Fixture::create().await;
    f.branch("labowner/app", &f.owner, "mcp-branch").await;

    let mcp_call = |tool: &'static str, args: Value| {
        let base = f.base.clone();
        let owner = f.owner.clone();
        async move {
            let answer: Value = reqwest::Client::new()
                .post(format!("{base}/api/v1/mcp"))
                .bearer_auth(&owner)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args },
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(answer["result"]["isError"], false, "{tool}: {answer}");
            answer
        }
    };

    mcp_call(
        "create_pr",
        json!({
            "owner": "labowner",
            "repo": "app",
            "title": "MCP PR",
            "head": "mcp-branch",
            "base": "main",
            "labels": ["bug"],
        }),
    )
    .await;
    assert_eq!(parse_labels(&f.pr(1).await), vec!["bug"]);

    mcp_call(
        "update_pr",
        json!({
            "owner": "labowner",
            "repo": "app",
            "number": 1,
            "title": "MCP PR updated",
            "milestone_id": f.milestone_id,
            "labels": ["urgent", "docs"],
        }),
    )
    .await;
    let pr = f.pr(1).await;
    assert_eq!(pr["title"], "MCP PR updated");
    assert_eq!(pr["milestone_id"], f.milestone_id);
    assert_eq!(
        parse_labels(&pr).into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["docs".to_string(), "urgent".to_string()])
    );

    mcp_call(
        "update_pr",
        json!({
            "owner": "labowner",
            "repo": "app",
            "number": 1,
            "labels": [],
        }),
    )
    .await;
    assert_eq!(f.pr(1).await["labels"], Value::Null);

    // OpenAPI marks `PullRequestResponse.reviewer_id` as deprecated and always null,
    // and neither POST nor PATCH advertises `reviewer_id`.
    let spec_resp = reqwest::Client::new()
        .get(format!("{}/api-docs/openapi.json", f.base))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(spec_resp.status(), 200);
    let spec: Value = spec_resp.json().await.unwrap();
    let reviewer_prop =
        &spec["components"]["schemas"]["PullRequestResponse"]["properties"]["reviewer_id"];
    assert_eq!(
        reviewer_prop["deprecated"],
        json!(true),
        "reviewer_id must be marked deprecated in OpenAPI: {reviewer_prop}"
    );
    let desc = reviewer_prop["description"].as_str().unwrap_or("");
    assert!(
        desc.to_ascii_lowercase().contains("always `null`"),
        "reviewer_id OpenAPI description must state always null: {desc:?}"
    );
    let post_desc = spec["paths"]["/repos/{owner}/{name}/pulls"]["post"]["requestBody"]
        ["description"]
        .as_str()
        .unwrap_or("");
    let patch_desc = spec["paths"]["/repos/{owner}/{name}/pulls/{number}"]["patch"]["requestBody"]
        ["description"]
        .as_str()
        .unwrap_or("");
    assert!(!post_desc.contains("reviewer_id"), "{post_desc}");
    assert!(!patch_desc.contains("reviewer_id"), "{patch_desc}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_label_names_survive_http_patch_down_and_up_on_sqlite() {
    use sea_orm::{ActiveModelTrait, QueryOrder, Set};
    use sea_orm_migration::{MigratorTrait, SchemaManager};

    // Single-connection SQLite pool: required when driving `Migrator::down`/`up`
    // directly so no second pooled connection holds a stale schema cache.
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("long-labels-roundtrip.db");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let db = rg_db::connect_with_pool(&db_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect single-connection sqlite");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("create repo root");
    let state = crate::common::build_test_app_state(db.clone(), repo_root);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve test app");
    });
    let base = format!("http://{addr}");

    let (owner, _) = register_full(&base, "labowner", "labowner@example.com").await;
    let repo_id = create_initialised_repo(&base, &owner, "app").await;

    let http = reqwest::Client::new();
    let call_api = |method: Method, path: String, body: Option<Value>| {
        let http = http.clone();
        let base = base.clone();
        let owner = owner.clone();
        async move {
            let mut req = http
                .request(method, format!("{base}/api/v1/repos/labowner/{path}"))
                .bearer_auth(&owner);
            if let Some(body) = body {
                req = req.json(&body);
            }
            let resp = req.send().await.expect("HTTP request");
            let status = resp.status().as_u16();
            let text = resp.text().await.expect("HTTP body");
            let parsed: Value = serde_json::from_str(&text).unwrap_or(json!(text));
            (status, parsed)
        }
    };

    for branch in ["long-one", "long-both"] {
        let (s, body) = call_api(
            Method::POST,
            format!("app/contents/{branch}.txt"),
            Some(json!({
                "content": format!("{branch}\n"),
                "message": branch,
                "branch": branch,
                "from": "main",
            })),
        )
        .await;
        assert!(s == 200 || s == 201, "{s}: {body}");
    }

    let long_255 = "a".repeat(255);
    let long_256 = format!("{long_255}b");
    let now = chrono::Utc::now();
    let id_255 = rg_db::entities::label::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        name: Set(long_255.clone()),
        color: Set("#111111".to_string()),
        description: Set(Some("255 chars".to_string())),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&db)
    .await
    .expect("insert 255-char label")
    .id;
    let id_256 = rg_db::entities::label::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        name: Set(long_256.clone()),
        color: Set("#222222".to_string()),
        description: Set(Some("256 chars".to_string())),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&db)
    .await
    .expect("insert 256-char legacy label")
    .id;

    let (s, pr1) = call_api(
        Method::POST,
        "app/pulls".to_string(),
        Some(opened("long-one", json!({}))),
    )
    .await;
    assert_eq!(s, 201, "{pr1}");
    let pr1_id = pr1["id"].as_i64().unwrap();

    let (s, pr2) = call_api(
        Method::POST,
        "app/pulls".to_string(),
        Some(opened("long-both", json!({}))),
    )
    .await;
    assert_eq!(s, 201, "{pr2}");
    let pr2_id = pr2["id"].as_i64().unwrap();

    // Assign only the 256-char label to PR #1 and both labels to PR #2 via HTTP PATCH.
    let (s, patched1) = call_api(
        Method::PATCH,
        "app/pulls/1".to_string(),
        Some(json!({ "labels": [&long_256] })),
    )
    .await;
    assert_eq!(s, 200, "{patched1}");
    assert_eq!(parse_labels(&patched1), vec![long_256.clone()]);

    let (s, patched2) = call_api(
        Method::PATCH,
        "app/pulls/2".to_string(),
        Some(json!({ "labels": [&long_255, &long_256] })),
    )
    .await;
    assert_eq!(s, 200, "{patched2}");
    assert_eq!(
        parse_labels(&patched2).into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([long_255.clone(), long_256.clone()])
    );

    let linked_ids = |pr_id: i64| {
        let db = db.clone();
        async move {
            rg_db::entities::pr_label::Entity::find()
                .filter(rg_db::entities::pr_label::Column::PrId.eq(pr_id))
                .order_by_asc(rg_db::entities::pr_label::Column::LabelId)
                .all(&db)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.label_id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(linked_ids(pr1_id).await, vec![id_256]);
    assert_eq!(linked_ids(pr2_id).await, vec![id_255, id_256]);

    // Roll migration 000075 down and back up on the standard SQLite schema, with those
    // that came after it.
    let migrations = rg_db::migrations::Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == "m20261228_000075_pull_request_labels")
        .expect("migration 000075 is on the list");
    let steps = u32::try_from(migrations.len() - position).unwrap();
    rg_db::migrations::Migrator::down(&db, Some(steps))
        .await
        .expect("down migration 000075");
    let has_table = SchemaManager::new(&db).has_table("pr_labels").await;
    assert!(!has_table.unwrap(), "migration 000075 was not rolled back");
    rg_db::migrations::Migrator::up(&db, Some(steps))
        .await
        .expect("up migration 000075");

    // Exact label IDs and HTTP responses must match after down -> up.
    assert_eq!(linked_ids(pr1_id).await, vec![id_256]);
    assert_eq!(linked_ids(pr2_id).await, vec![id_255, id_256]);
    let (s, got1) = call_api(Method::GET, "app/pulls/1".to_string(), None).await;
    assert_eq!(s, 200, "{got1}");
    assert_eq!(parse_labels(&got1), vec![long_256.clone()]);
    let (s, got2) = call_api(Method::GET, "app/pulls/2".to_string(), None).await;
    assert_eq!(s, 200, "{got2}");
    assert_eq!(
        parse_labels(&got2).into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([long_255, long_256])
    );

    server.abort();
}
