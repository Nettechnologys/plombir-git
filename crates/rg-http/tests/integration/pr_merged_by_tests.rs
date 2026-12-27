//! The timeline of a merged pull request, the notification and the webhook name
//! the person whose merge it was, whichever of the three ways it was asked for.

use serde_json::{json, Value};

use crate::common::{create_initialised_repo, register_full, spawn_test_app_with_db};

struct Forge {
    base: String,
    http: reqwest::Client,
    author: String,
    maintainer: String,
}

impl Forge {
    async fn send(&self, request: reqwest::RequestBuilder, token: &str) -> Value {
        let response = request.bearer_auth(token).send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        serde_json::from_str(&body).unwrap_or(Value::Null)
    }

    /// Open a pull request as the author and return its URL.
    async fn open(&self, branch: &str) -> String {
        let repo = format!("{}/api/v1/repos/author/app", self.base);
        self.send(
            self.http
                .post(format!("{repo}/contents/{branch}.txt"))
                .json(&json!({
                    "content": "work\n", "message": "work", "branch": branch, "from": "main",
                })),
            &self.author,
        )
        .await;
        let opened = self
            .send(
                self.http
                    .post(format!("{repo}/pulls"))
                    .json(&json!({ "title": branch, "head": branch, "base": "main" })),
                &self.author,
            )
            .await;
        format!("{repo}/pulls/{}", opened["number"])
    }

    /// The `pull_request_merged` events of `pull`, once it is merged.
    async fn merged_events(&self, pull: &str) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let timeline = self
                .send(self.http.get(format!("{pull}/timeline")), &self.author)
                .await;
            let merged: Vec<Value> = timeline
                .as_array()
                .expect("the timeline is a list")
                .iter()
                .filter(|event| event["kind"] == "pull_request_merged")
                .cloned()
                .collect();
            if !merged.is_empty() || tokio::time::Instant::now() >= deadline {
                return merged;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// What the notifications of `token` say of the pull request `title` being
    /// merged.
    async fn told_of_merge(&self, token: &str, title: &str) -> Vec<String> {
        let listed = self
            .send(
                self.http
                    .get(format!("{}/api/v1/notifications?per_page=100", self.base)),
                token,
            )
            .await;
        let rows = listed["data"].as_array().or(listed.as_array());
        rows.unwrap_or_else(|| panic!("no list of notifications: {listed}"))
            .iter()
            .filter_map(|row| row["body"].as_str())
            .filter(|body| body.ends_with(&format!(" merged: {title}")))
            .map(str::to_owned)
            .collect()
    }
}

/// `read` until it answers something other than nothing.
async fn eventually<T, F: std::future::Future<Output = Vec<T>>>(read: impl Fn() -> F) -> Vec<T> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let found = read().await;
        if !found.is_empty() || tokio::time::Instant::now() >= deadline {
            return found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everybody_is_told_who_merged() {
    let (base, db) = spawn_test_app_with_db().await;
    let (author, _) = register_full(&base, "author", "author@example.com").await;
    let (maintainer, maintainer_id) =
        register_full(&base, "maintainer", "maintainer@example.com").await;
    create_initialised_repo(&base, &author, "app").await;
    let forge = Forge {
        base,
        http: reqwest::Client::new(),
        author,
        maintainer,
    };
    forge
        .send(
            forge
                .http
                .post(format!(
                    "{}/api/v1/repos/author/app/collaborators",
                    forge.base
                ))
                .json(&json!({ "user_id": maintainer_id, "permission": "write" })),
            &forge.author,
        )
        .await;

    let repo = format!("{}/api/v1/repos/author/app", forge.base);
    for token in [&forge.author, &forge.maintainer] {
        forge
            .send(
                forge
                    .http
                    .put(format!("{repo}/watch"))
                    .json(&json!({ "state": "watching" })),
                token,
            )
            .await;
    }
    // Nobody is there to take it: the delivery is written down all the same.
    let hook = forge
        .send(
            forge.http.post(format!("{repo}/hooks")).json(&json!({
                "url": "https://hooks.example.invalid/merged",
                "events": ["pull_request.merged"],
            })),
            &forge.author,
        )
        .await["id"]
        .as_i64()
        .unwrap();

    // Whoever pressed the button saw it merged. Who asked for it earlier did not.
    for (branch, method, path, is_told) in [
        ("button", reqwest::Method::POST, "merge", false),
        ("auto", reqwest::Method::PUT, "auto-merge", true),
        ("queue", reqwest::Method::PUT, "merge-queue", true),
    ] {
        let pull = forge.open(branch).await;
        let head = crate::common::head_of(&pull, &forge.maintainer).await;
        forge
            .send(
                forge
                    .http
                    .request(method, format!("{pull}/{path}"))
                    .json(&json!({ "strategy": "merge", "head_sha": head })),
                &forge.maintainer,
            )
            .await;

        let merged = forge.merged_events(&pull).await;
        assert_eq!(merged.len(), 1, "{path}: {merged:?}");
        assert_eq!(
            merged[0]["actor"]["username"], "maintainer",
            "{path}: {merged:?}"
        );

        let says = [format!("maintainer merged: {branch}")];
        let author = eventually(|| forge.told_of_merge(&forge.author, branch)).await;
        assert_eq!(author, says, "{path}");
        // One insert writes both, so this one is there by now or never will be.
        let maintainer = forge.told_of_merge(&forge.maintainer, branch).await;
        assert_eq!(maintainer, says[..usize::from(is_told)], "{path}");

        let sent = eventually(|| async {
            rg_core::webhook::service::list_deliveries(&db, hook)
                .await
                .unwrap()
                .iter()
                .map(|delivery| {
                    serde_json::from_str(delivery.request_payload.as_deref().unwrap()).unwrap()
                })
                .filter(|payload: &Value| payload["pull_request"]["title"] == branch)
                .collect()
        })
        .await;
        assert_eq!(sent.len(), 1, "{path}: {sent:?}");
        let pull_request = &sent[0]["pull_request"];
        assert_eq!(
            pull_request["merged_by"],
            json!({ "id": maintainer_id, "login": "maintainer" }),
            "{path}"
        );
        // What receivers read before it was there.
        for field in ["id", "repo_id", "number", "merge_commit_sha", "strategy"] {
            assert!(!pull_request[field].is_null(), "{path}: {field}: {sent:?}");
        }
    }
}
