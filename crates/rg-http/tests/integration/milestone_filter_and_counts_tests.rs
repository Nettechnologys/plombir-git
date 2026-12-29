//! Milestone filter (`?milestone_id=`) across issue/PR/AI/MCP listings and
//! combined open/closed counters in milestone responses (card_ef39a9fb4ca4).

use sea_orm::ActiveValue::{NotSet, Set};
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    owner: String,
    owner_id: i64,
    repo_id: i64,
    other_repo_id: i64,
    http: reqwest::Client,
}

impl Fixture {
    async fn create() -> Self {
        let (base, db) = spawn_test_app_with_db().await;
        let (owner, owner_id) = register_full(&base, "msowner", "msowner@example.test").await;
        let repo_id = create_repo(&base, &owner, "app").await;
        let other_repo_id = create_repo(&base, &owner, "other").await;
        Self {
            base,
            db,
            owner,
            owner_id,
            repo_id,
            other_repo_id,
            http: reqwest::Client::new(),
        }
    }

    async fn create_milestone(&self, repo: &str, title: &str) -> Value {
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/repos/msowner/{repo}/milestones",
                self.base
            ))
            .bearer_auth(&self.owner)
            .json(&json!({ "title": title }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        resp.json().await.unwrap()
    }

    async fn create_label(&self, repo: &str, name: &str) {
        let resp = self
            .http
            .post(format!("{}/api/v1/repos/msowner/{repo}/labels", self.base))
            .bearer_auth(&self.owner)
            .json(&json!({ "name": name, "color": "#112233" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }

    async fn create_issue(
        &self,
        repo: &str,
        title: &str,
        milestone_id: Option<i64>,
        labels: Option<&[&str]>,
    ) -> Value {
        let mut body = json!({ "title": title });
        if let Some(m) = milestone_id {
            body["milestone_id"] = json!(m);
        }
        if let Some(l) = labels {
            body["labels"] = json!(l);
        }
        let resp = self
            .http
            .post(format!("{}/api/v1/repos/msowner/{repo}/issues", self.base))
            .bearer_auth(&self.owner)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        resp.json().await.unwrap()
    }

    async fn set_issue_state(&self, repo: &str, number: i64, state: &str) {
        let resp = self
            .http
            .patch(format!(
                "{}/api/v1/repos/msowner/{repo}/issues/{number}",
                self.base
            ))
            .bearer_auth(&self.owner)
            .json(&json!({ "state": state }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    async fn seed_pr(
        &self,
        repo_id: i64,
        number: i64,
        title: &str,
        state: &str,
        milestone_id: Option<i64>,
    ) {
        let at = chrono::Utc::now() + chrono::Duration::seconds(number);
        rg_db::ops::pull_request_ops::create(
            &self.db,
            rg_db::entities::pull_request::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                number: Set(number),
                title: Set(title.to_string()),
                body: Set(None),
                state: Set(state.to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(self.owner_id),
                reviewer_id: Set(None),
                head_branch: Set(format!("branch-{number}")),
                base_branch: Set("main".to_string()),
                head_sha: Set(None),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                head_is_external: Set(false),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(milestone_id),
                labels: Set(None),
                created_at: Set(at),
                updated_at: Set(at),
                closed_at: Set(None),
                merged_at: Set(None),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
                closing_issues: NotSet,
            },
        )
        .await
        .expect("seed pull request");
    }

    async fn get_raw(&self, path: &str, token: Option<&str>) -> (u16, String) {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap();
        (status, body)
    }

    async fn get_json(&self, path: &str) -> (u16, Value) {
        let (status, text) = self.get_raw(path, Some(&self.owner)).await;
        let body: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!("expected JSON from {path} (status {status}): {e}; body={text:?}")
        });
        (status, body)
    }

    async fn mcp_raw(&self, name: &str, arguments: Value) -> Value {
        self.http
            .post(format!("{}/api/v1/mcp", self.base))
            .bearer_auth(&self.owner)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn mcp_call(&self, name: &str, arguments: Value) -> Value {
        let resp = self.mcp_raw(name, arguments).await;
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
            .expect("MCP response text is JSON")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milestone_filter_narrows_issues_prs_totals_labels_ai_and_mcp() {
    let f = Fixture::create().await;
    f.create_label("app", "bug").await;

    let m1 = f.create_milestone("app", "v1.0").await;
    let m2 = f.create_milestone("app", "v2.0").await;
    let foreign = f.create_milestone("other", "other-v1").await;
    let m1_id = m1["id"].as_i64().unwrap();
    let m2_id = m2["id"].as_i64().unwrap();
    let foreign_id = foreign["id"].as_i64().unwrap();

    // Issues in `app`: 3 in m1 (2 open with `bug`, 1 closed with `bug`), 1 in m2, 1 unmilestoned.
    let i1 = f
        .create_issue("app", "m1 open 1", Some(m1_id), Some(&["bug"]))
        .await;
    let i2 = f
        .create_issue("app", "m1 open 2", Some(m1_id), Some(&["bug"]))
        .await;
    let i3 = f
        .create_issue("app", "m1 closed", Some(m1_id), Some(&["bug"]))
        .await;
    f.set_issue_state("app", i3["number"].as_i64().unwrap(), "closed")
        .await;
    let _i4 = f
        .create_issue("app", "m2 open", Some(m2_id), Some(&["bug"]))
        .await;
    let _i5 = f
        .create_issue("app", "no milestone", None, Some(&["bug"]))
        .await;
    // Foreign issue in `other` with `foreign_id`.
    let _foreign_issue = f
        .create_issue("other", "foreign issue", Some(foreign_id), None)
        .await;

    // PRs in `app`: 2 open + 1 merged in m1, 1 open in m2, 1 open without milestone.
    f.seed_pr(f.repo_id, 1, "pr m1 open 1", "open", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 2, "pr m1 open 2", "open", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 3, "pr m1 merged", "merged", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 4, "pr m2 open", "open", Some(m2_id))
        .await;
    f.seed_pr(f.repo_id, 5, "pr none", "open", None).await;
    f.seed_pr(f.other_repo_id, 1, "pr foreign", "open", Some(foreign_id))
        .await;

    // 1. REST issues list: milestone_id narrows both rows and pagination.total.
    let (status, page) = f
        .get_json(&format!(
            "/api/v1/repos/msowner/app/issues?milestone_id={m1_id}&state=open&per_page=1&page=1"
        ))
        .await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["pagination"]["total"], 2, "{page}");
    assert_eq!(page["pagination"]["total_pages"], 2, "{page}");
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["milestone_id"], m1_id);

    // 2. REST issues list with label filter + milestone_id: narrows both rows and total.
    let (status, labelled) = f
        .get_json(&format!(
            "/api/v1/repos/msowner/app/issues?label=bug&milestone_id={m1_id}&state=open&per_page=1"
        ))
        .await;
    assert_eq!(status, 200, "{labelled}");
    assert_eq!(labelled["pagination"]["total"], 2, "{labelled}");
    assert_eq!(labelled["pagination"]["total_pages"], 2, "{labelled}");
    assert_eq!(labelled["data"].as_array().unwrap().len(), 1);
    let num = labelled["data"][0]["number"].as_i64().unwrap();
    assert!(
        num == i1["number"].as_i64().unwrap() || num == i2["number"].as_i64().unwrap(),
        "{labelled}"
    );

    // 3. REST PRs list: milestone_id narrows both rows and pagination.total.
    let (status, prs) = f
        .get_json(&format!(
            "/api/v1/repos/msowner/app/pulls?milestone_id={m1_id}&state=open&per_page=1&page=1"
        ))
        .await;
    assert_eq!(status, 200, "{prs}");
    assert_eq!(prs["pagination"]["total"], 2, "{prs}");
    assert_eq!(prs["pagination"]["total_pages"], 2, "{prs}");
    assert_eq!(prs["data"].as_array().unwrap().len(), 1);
    assert_eq!(prs["data"][0]["milestone_id"], m1_id);

    // 4. Foreign milestone behaves identically to a nonexistent milestone on both lists.
    for resource in ["issues", "pulls"] {
        let foreign_resp = f
            .get_json(&format!(
                "/api/v1/repos/msowner/app/{resource}?milestone_id={foreign_id}"
            ))
            .await;
        let missing_resp = f
            .get_json(&format!(
                "/api/v1/repos/msowner/app/{resource}?milestone_id=9999999"
            ))
            .await;
        assert_eq!(foreign_resp.0, 200, "{resource}: {foreign_resp:?}");
        assert_eq!(foreign_resp, missing_resp, "{resource} foreign vs missing");
        assert_eq!(foreign_resp.1["pagination"]["total"], 0);
        assert!(foreign_resp.1["data"].as_array().unwrap().is_empty());
    }

    // 5. AI endpoints and MCP tools filter by milestone_id too.
    let (status, ai_issues) = f
        .get_json(&format!(
            "/api/v1/ai/repos/msowner/app/issues?state=all&milestone_id={m1_id}"
        ))
        .await;
    assert_eq!(status, 200, "{ai_issues}");
    assert_eq!(ai_issues.as_array().unwrap().len(), 3, "{ai_issues}");

    let (status, ai_prs) = f
        .get_json(&format!(
            "/api/v1/ai/repos/msowner/app/prs?state=all&milestone_id={m1_id}"
        ))
        .await;
    assert_eq!(status, 200, "{ai_prs}");
    assert_eq!(ai_prs.as_array().unwrap().len(), 3, "{ai_prs}");

    let mcp_issues = f
        .mcp_call(
            "ai_list_issues",
            json!({ "owner": "msowner", "repo": "app", "state": "open", "milestone_id": m1_id }),
        )
        .await;
    assert_eq!(mcp_issues.as_array().unwrap().len(), 2, "{mcp_issues}");

    let mcp_prs = f
        .mcp_call(
            "ai_list_prs",
            json!({ "owner": "msowner", "repo": "app", "state": "all", "milestone_id": m1_id }),
        )
        .await;
    assert_eq!(mcp_prs.as_array().unwrap().len(), 3, "{mcp_prs}");

    let mcp_foreign_prs = f
        .mcp_call(
            "ai_list_prs",
            json!({ "owner": "msowner", "repo": "app", "state": "all", "milestone_id": foreign_id }),
        )
        .await;
    assert!(mcp_foreign_prs.as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milestone_responses_combine_issue_and_pr_open_and_closed_counts() {
    let f = Fixture::create().await;

    let m1 = f.create_milestone("app", "Release 1").await;
    assert_eq!(m1["open_issues"], 0, "new milestone starts at 0 open");
    assert_eq!(m1["closed_issues"], 0, "new milestone starts at 0 closed");
    let m2 = f.create_milestone("app", "Release 2").await;
    let m1_id = m1["id"].as_i64().unwrap();
    let m2_id = m2["id"].as_i64().unwrap();

    // m1: 2 open issues, 1 closed issue, 1 open PR, 1 merging PR (open), 1 closed PR, 1 merged PR (closed)
    // => open_issues = 2 + 1 + 1 = 4, closed_issues = 1 + 1 + 1 = 3.
    f.create_issue("app", "open 1", Some(m1_id), None).await;
    f.create_issue("app", "open 2", Some(m1_id), None).await;
    let closed_i = f.create_issue("app", "closed 1", Some(m1_id), None).await;
    f.set_issue_state("app", closed_i["number"].as_i64().unwrap(), "closed")
        .await;
    f.seed_pr(f.repo_id, 1, "pr open", "open", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 2, "pr merging", "merging", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 3, "pr closed", "closed", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 4, "pr merged", "merged", Some(m1_id))
        .await;

    // m2 stays empty (0 / 0). Unmilestoned items do not affect any milestone.
    f.create_issue("app", "unmilestoned", None, None).await;
    f.seed_pr(f.repo_id, 5, "pr unmilestoned", "open", None)
        .await;

    // GET /milestones
    let (status, list) = f.get_json("/api/v1/repos/msowner/app/milestones").await;
    assert_eq!(status, 200, "{list}");
    let items = list.as_array().unwrap();
    assert_eq!(items.len(), 2);
    let listed_m1 = items.iter().find(|m| m["id"] == m1_id).unwrap();
    let listed_m2 = items.iter().find(|m| m["id"] == m2_id).unwrap();
    assert_eq!(listed_m1["open_issues"], 4, "{listed_m1}");
    assert_eq!(listed_m1["closed_issues"], 3, "{listed_m1}");
    assert_eq!(listed_m2["open_issues"], 0, "{listed_m2}");
    assert_eq!(listed_m2["closed_issues"], 0, "{listed_m2}");

    // GET /milestones/{id}
    let (status, single) = f
        .get_json(&format!("/api/v1/repos/msowner/app/milestones/{m1_id}"))
        .await;
    assert_eq!(status, 200, "{single}");
    assert_eq!(single["open_issues"], 4, "{single}");
    assert_eq!(single["closed_issues"], 3, "{single}");

    // PATCH /milestones/{id} returns updated row with counts too.
    let patched: Value = f
        .http
        .patch(format!(
            "{}/api/v1/repos/msowner/app/milestones/{m1_id}",
            f.base
        ))
        .bearer_auth(&f.owner)
        .json(&json!({ "title": "Release 1.0" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["title"], "Release 1.0");
    assert_eq!(patched["open_issues"], 4, "{patched}");
    assert_eq!(patched["closed_issues"], 3, "{patched}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milestone_filter_boundary_and_invalid_values_on_rest_ai_and_mcp() {
    let f = Fixture::create().await;
    let m1 = f.create_milestone("app", "v1.0").await;
    let m1_id = m1["id"].as_i64().unwrap();
    f.create_issue("app", "open in m1", Some(m1_id), None).await;
    f.seed_pr(f.repo_id, 1, "pr open in m1", "open", Some(m1_id))
        .await;

    // `?milestone_id=0` -> 200 empty across REST, ai.rs, and MCP.
    for path in [
        "/api/v1/repos/msowner/app/issues?milestone_id=0",
        "/api/v1/repos/msowner/app/pulls?milestone_id=0",
    ] {
        let (status, body) = f.get_json(path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(body["pagination"]["total"], 0, "{path}: {body}");
        assert!(
            body["data"].as_array().unwrap().is_empty(),
            "{path}: {body}"
        );
    }
    for path in [
        "/api/v1/ai/repos/msowner/app/issues?milestone_id=0",
        "/api/v1/ai/repos/msowner/app/prs?milestone_id=0",
    ] {
        let (status, body) = f.get_json(path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert!(body.as_array().unwrap().is_empty(), "{path}: {body}");
    }
    for tool in ["ai_list_issues", "ai_list_prs"] {
        let empty = f
            .mcp_call(
                tool,
                json!({ "owner": "msowner", "repo": "app", "milestone_id": 0 }),
            )
            .await;
        assert!(empty.as_array().unwrap().is_empty(), "{tool}: {empty}");
    }

    // `?milestone_id=` and `?milestone_id=abc` -> 400 on REST and ai.rs.
    for path in [
        "/api/v1/repos/msowner/app/issues?milestone_id=",
        "/api/v1/repos/msowner/app/issues?milestone_id=abc",
        "/api/v1/repos/msowner/app/pulls?milestone_id=",
        "/api/v1/repos/msowner/app/pulls?milestone_id=abc",
        "/api/v1/ai/repos/msowner/app/issues?milestone_id=",
        "/api/v1/ai/repos/msowner/app/issues?milestone_id=abc",
        "/api/v1/ai/repos/msowner/app/prs?milestone_id=",
        "/api/v1/ai/repos/msowner/app/prs?milestone_id=abc",
    ] {
        let (status, body) = f.get_raw(path, Some(&f.owner)).await;
        assert_eq!(status, 400, "{path}: {body}");
    }

    // MCP `ai_list_issues` and `ai_list_prs`: null / absent = unfiltered,
    // non-integer = isError naming `milestone_id`.
    for tool in ["ai_list_issues", "ai_list_prs"] {
        for args in [
            json!({ "owner": "msowner", "repo": "app" }),
            json!({ "owner": "msowner", "repo": "app", "milestone_id": null }),
        ] {
            let items = f.mcp_call(tool, args.clone()).await;
            assert_eq!(items.as_array().unwrap().len(), 1, "{tool} {args}: {items}");
        }
        for bad in [json!("7"), json!("abc"), json!(""), json!(7.5), json!(true)] {
            let resp = f
                .mcp_raw(
                    tool,
                    json!({ "owner": "msowner", "repo": "app", "milestone_id": bad }),
                )
                .await;
            assert_eq!(resp["result"]["isError"], true, "{tool} {bad}: {resp}");
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(
                text.contains("milestone_id"),
                "{tool} {bad} error must name milestone_id: {text}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milestone_counts_decrement_after_deleting_issues_and_prs() {
    let f = Fixture::create().await;
    let m1 = f.create_milestone("app", "Release del").await;
    let m1_id = m1["id"].as_i64().unwrap();

    let open_i1 = f.create_issue("app", "open 1", Some(m1_id), None).await;
    let _open_i2 = f.create_issue("app", "open 2", Some(m1_id), None).await;
    let closed_i = f.create_issue("app", "closed 1", Some(m1_id), None).await;
    f.set_issue_state("app", closed_i["number"].as_i64().unwrap(), "closed")
        .await;
    f.seed_pr(f.repo_id, 1, "pr open", "open", Some(m1_id))
        .await;
    f.seed_pr(f.repo_id, 2, "pr closed", "closed", Some(m1_id))
        .await;

    let assert_counts = |expected_open: i64, expected_closed: i64| {
        let f = &f;
        async move {
            let (s_single, single) = f
                .get_json(&format!("/api/v1/repos/msowner/app/milestones/{m1_id}"))
                .await;
            assert_eq!(s_single, 200, "{single}");
            assert_eq!(single["open_issues"], expected_open, "{single}");
            assert_eq!(single["closed_issues"], expected_closed, "{single}");

            let (s_list, list) = f.get_json("/api/v1/repos/msowner/app/milestones").await;
            assert_eq!(s_list, 200, "{list}");
            let row = list
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == m1_id)
                .unwrap();
            assert_eq!(row["open_issues"], expected_open, "{row}");
            assert_eq!(row["closed_issues"], expected_closed, "{row}");
        }
    };

    assert_counts(3, 2).await;

    // Delete an open issue.
    let resp = f
        .http
        .delete(format!(
            "{}/api/v1/repos/msowner/app/issues/{}",
            f.base,
            open_i1["number"].as_i64().unwrap()
        ))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_counts(2, 2).await;

    // Delete a closed issue.
    let resp = f
        .http
        .delete(format!(
            "{}/api/v1/repos/msowner/app/issues/{}",
            f.base,
            closed_i["number"].as_i64().unwrap()
        ))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_counts(2, 1).await;

    // Delete an open PR.
    let resp = f
        .http
        .delete(format!("{}/api/v1/repos/msowner/app/pulls/1", f.base))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_counts(1, 1).await;

    // Delete a closed PR.
    let resp = f
        .http
        .delete(format!("{}/api/v1/repos/msowner/app/pulls/2", f.base))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_counts(1, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_repo_milestones_are_hidden_from_outsiders() {
    let f = Fixture::create().await;
    let (outsider, _) = register_full(&f.base, "msoutsider", "msoutsider@example.test").await;

    let resp = f
        .http
        .post(format!("{}/api/v1/repos", f.base))
        .bearer_auth(&f.owner)
        .json(&json!({ "name": "secret-ms", "is_private": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let secret_repo_id = resp.json::<Value>().await.unwrap()["id"].as_i64().unwrap();

    let ms = f.create_milestone("secret-ms", "Secret Milestone").await;
    let ms_id = ms["id"].as_i64().unwrap();
    f.create_issue("secret-ms", "secret issue", Some(ms_id), None)
        .await;
    f.seed_pr(secret_repo_id, 1, "secret pr", "open", Some(ms_id))
        .await;

    // Owner sees the private milestone and its counts.
    let (status, owner_ms) = f
        .get_json(&format!(
            "/api/v1/repos/msowner/secret-ms/milestones/{ms_id}"
        ))
        .await;
    assert_eq!(status, 200, "{owner_ms}");
    assert_eq!(owner_ms["open_issues"], 2, "{owner_ms}");

    // Outsider and anonymous cannot read the private repo's milestones or counts.
    for path in [
        "/api/v1/repos/msowner/secret-ms/milestones".to_string(),
        format!("/api/v1/repos/msowner/secret-ms/milestones/{ms_id}"),
    ] {
        let (status, body) = f.get_raw(&path, Some(&outsider)).await;
        assert!(
            status == 403 || status == 404,
            "outsider {path} expected 403/404, got {status}: {body}"
        );
        assert!(
            !body.contains("Secret Milestone") && !body.contains("open_issues"),
            "outsider {path} leaked private milestone data: {body}"
        );

        let (anon_status, anon_body) = f.get_raw(&path, None).await;
        assert!(
            anon_status == 401 || anon_status == 403 || anon_status == 404,
            "anonymous {path} expected 401/403/404, got {anon_status}: {anon_body}"
        );
        assert!(
            !anon_body.contains("Secret Milestone") && !anon_body.contains("open_issues"),
            "anonymous {path} leaked private milestone data: {anon_body}"
        );
    }

    // Outsider also cannot probe the private milestone's id via a public repo.
    let (status, body) = f
        .get_raw(
            &format!("/api/v1/repos/msowner/app/milestones/{ms_id}"),
            Some(&outsider),
        )
        .await;
    assert_eq!(status, 404, "{body}");
    assert!(
        !body.contains("Secret Milestone") && !body.contains("open_issues"),
        "cross-repo probe leaked private milestone data: {body}"
    );
}
