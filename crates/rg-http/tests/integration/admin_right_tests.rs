//! What an administrator of the instance writes is written on a right they still
//! have (card_f4cbaa4879b4).
//!
//! The gate asks when the request comes in. Every write asks once more in its own
//! transaction, so of a request and a withdrawal of the right that meet, the one
//! that comes second to the database sees the first.

use std::collections::BTreeSet;

use reqwest::Method;
use rg_db::sea_orm::{ConnectionTrait, TransactionTrait};
use rg_http::route_table::Access;
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_routes_and_db};

/// Routes behind the same gate that write nothing on the administrator's word: one
/// asks a sign-in provider whether it answers, the other sends a recorded
/// delivery to its hook again.
const ONLY_ASK: [&str; 2] = [
    "POST /api/v1/admin/sso/providers/{id}/test",
    "POST /api/v1/admin/hooks/{id}/deliveries/{delivery_id}/redeliver",
];

struct Instance {
    base: String,
    db: rg_db::DatabaseConnection,
    /// The first administrator, who stays one.
    owner: String,
    eve: String,
    eve_id: i64,
}

impl Instance {
    async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.expect("an answer");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// Something the owner has set up, by its id.
    async fn made(&self, path: &str, body: Value) -> i64 {
        let (status, answer) = self
            .call(&self.owner, Method::POST, path, Some(&body))
            .await;
        assert_eq!(status, 201, "POST {path}: {answer}");
        answer["id"].as_i64().expect("an id")
    }

    async fn sql(&self, statement: &str) {
        self.db
            .execute_unprepared(statement)
            .await
            .expect("a statement");
    }

    /// The request is past the gate when the right goes: the withdrawal is written,
    /// and committed only while the request waits for its turn to write.
    async fn refused(&self, method: Method, path: &str, body: Option<&Value>) {
        let withdrawal = self.db.begin().await.expect("a transaction");
        withdrawal
            .execute_unprepared(&format!(
                "UPDATE users SET is_admin = FALSE WHERE id = {}",
                self.eve_id
            ))
            .await
            .expect("withdraw the right");
        let ((status, answer), ()) =
            tokio::join!(self.call(&self.eve, method.clone(), path, body), async {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                withdrawal.commit().await.expect("commit the withdrawal");
            });
        assert_eq!(
            (status, answer["error"]["message"].as_str()),
            (403, Some("admin required")),
            "{method} {path} on a right that is gone: {answer}"
        );
        self.sql(&format!(
            "UPDATE users SET is_admin = TRUE WHERE id = {}",
            self.eve_id
        ))
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_an_administrator_asks_for_is_written_once_they_are_none() {
    let (base, facts, db) = spawn_test_app_with_routes_and_db().await;
    let (owner, _) = register_full(&base, "right-owner", "right-owner@example.com").await;
    let (eve, eve_id) = register_full(&base, "right-eve", "right-eve@example.com").await;
    let (_, edited) = register_full(&base, "right-edited", "right-edited@example.com").await;
    let (_, closed) = register_full(&base, "right-closed", "right-closed@example.com").await;
    let (_, deleted) = register_full(&base, "right-deleted", "right-deleted@example.com").await;
    create_repo(&base, &owner, "right-repo").await;
    let instance = Instance {
        base,
        db,
        owner,
        eve,
        eve_id,
    };
    instance
        .sql(&format!(
            "UPDATE users SET is_admin = TRUE WHERE id = {eve_id}"
        ))
        .await;
    instance
        .sql(&format!(
            "UPDATE users SET mfa_enabled = TRUE, login_attempts = 3 WHERE id = {edited}"
        ))
        .await;
    instance
        .made("/api/v1/orgs", json!({ "name": "right-org" }))
        .await;
    let hook = json!({ "url": "https://example.com/hook", "events": ["push"] });
    let hook_id = instance.made("/api/v1/admin/hooks", hook.clone()).await;
    let runner = |name: &str| json!({ "repository": "right-owner/right-repo", "name": name });
    let runner_id = instance
        .made("/api/v1/runners/register", runner("there"))
        .await;
    let provider = |slug: &str| {
        json!({
            "name": slug,
            "slug": slug,
            "provider_type": "oidc",
            "client_id": "client",
            "client_secret": "secret",
            "discovery_url": "https://idp.example.com/.well-known/openid-configuration",
            "enabled": false,
        })
    };
    let provider_id = instance
        .made("/api/v1/admin/sso/providers", provider("there"))
        .await;

    let user = "/api/v1/admin/users/{id}";
    let hooks = "/api/v1/admin/hooks";
    let providers = "/api/v1/admin/sso/providers";
    let requests = [
        (
            Method::PATCH,
            user,
            edited.to_string(),
            Some(json!({ "display_name": "Edited" })),
        ),
        (
            Method::PATCH,
            user,
            closed.to_string(),
            Some(json!({ "is_active": false })),
        ),
        (
            Method::POST,
            "/api/v1/admin/users",
            String::new(),
            Some(json!({ "username": "right-new", "email": "right-new@example.com" })),
        ),
        (
            Method::POST,
            "/api/v1/admin/users/{id}/password-reset",
            edited.to_string(),
            None,
        ),
        (
            Method::POST,
            "/api/v1/admin/users/{id}/mfa/reset",
            edited.to_string(),
            None,
        ),
        (
            Method::POST,
            "/api/v1/admin/users/{id}/unlock",
            edited.to_string(),
            None,
        ),
        (Method::DELETE, user, deleted.to_string(), None),
        (
            Method::DELETE,
            "/api/v1/admin/orgs/{name}",
            "right-org".to_string(),
            None,
        ),
        (Method::POST, hooks, String::new(), Some(hook)),
        (
            Method::PATCH,
            "/api/v1/admin/hooks/{id}",
            hook_id.to_string(),
            Some(json!({ "active": false })),
        ),
        (
            Method::DELETE,
            "/api/v1/admin/hooks/{id}",
            hook_id.to_string(),
            None,
        ),
        (
            Method::POST,
            "/api/v1/runners/register",
            String::new(),
            Some(runner("new")),
        ),
        (
            Method::DELETE,
            "/api/v1/admin/runners/{id}",
            runner_id.to_string(),
            None,
        ),
        (
            Method::POST,
            providers,
            String::new(),
            Some(provider("new")),
        ),
        (
            Method::PATCH,
            "/api/v1/admin/sso/providers/{id}",
            provider_id.to_string(),
            Some(provider("renamed")),
        ),
        (
            Method::DELETE,
            "/api/v1/admin/sso/providers/{id}",
            provider_id.to_string(),
            None,
        ),
        (
            Method::PATCH,
            "/api/v1/admin/settings",
            String::new(),
            Some(json!({ "banner_message": "from somebody who left" })),
        ),
    ];

    // A route added behind the gate later has to be decided about here.
    let gated: BTreeSet<String> = facts
        .iter()
        .filter(|fact| matches!(fact.access, Access::InstanceAdmin) && fact.method != "GET")
        .map(|fact| fact.label())
        .collect();
    let asked: BTreeSet<String> = requests
        .iter()
        .map(|(method, path, ..)| format!("{method} {path}"))
        .chain(ONLY_ASK.map(String::from))
        .collect();
    assert_eq!(asked, gated, "the writes behind the administrators' gate");

    for (method, path, which, body) in requests {
        let path = path.replace("{id}", &which).replace("{name}", &which);
        instance.refused(method.clone(), &path, body.as_ref()).await;
        // And with the right back it goes through: nothing of the refused one was
        // kept, not a name and not a claim.
        let (status, answer) = instance
            .call(&instance.eve, method.clone(), &path, body.as_ref())
            .await;
        assert!(
            (200..300).contains(&status),
            "{method} {path} with the right: {status} {answer}"
        );
    }
}
