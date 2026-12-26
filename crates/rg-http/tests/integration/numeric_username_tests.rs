//! An account called `12345` and the account whose id is 12345 are two people
//! (card_0e74866642dd, audit finding F28).
//!
//! A username may consist of digits, and every field a person types a user into
//! read digits as an id. Whoever let `12345` in let in a stranger: the account
//! that happened to have that number. What is typed is a name, and an id is one
//! only where it says so: `#12345`, or a field that is called an id.

use reqwest::Method;
use sea_orm::{ActiveModelTrait as _, ActiveValue::Set};
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

const NUMBER: i64 = 12345;
const OWNER: &str = "digits-owner";

struct Fixture {
    base: String,
    owner: String,
    /// The account called `12345`.
    named: i64,
}

impl Fixture {
    /// `digits-owner/demo`, the account called `12345`, and a stranger whose id
    /// is 12345.
    async fn new() -> Self {
        let (base, db) = spawn_test_app_with_db().await;
        let (owner, _) = register_full(&base, OWNER, "digits-owner@example.com").await;
        let (_, named) = register_full(&base, "12345", "digits-named@example.com").await;
        assert_ne!(named, NUMBER, "fixture: the two are one account");
        let now = chrono::Utc::now();
        rg_db::entities::user::ActiveModel {
            id: Set(NUMBER),
            username: Set("digits-stranger".to_string()),
            email: Set("digits-stranger@example.com".to_string()),
            password_hash: Set(String::new()),
            is_admin: Set(false),
            is_active: Set(true),
            auth_provider: Set("local".to_string()),
            mfa_enabled: Set(false),
            login_attempts: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert the account with that id");
        create_repo(&base, &owner, "demo").await;
        Self { base, owner, named }
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let response = reqwest::Client::new()
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.owner)
            .json(&body)
            .send()
            .await
            .expect("request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// Create what holds an allow-list naming `person`, and answer whom it
    /// admitted.
    async fn admitted(&self, list: &AllowList, person: &str) -> Vec<i64> {
        let mut body = list.rule.clone();
        body[list.field] = json!([person]);
        let (status, created) = self
            .send(
                Method::POST,
                &format!("/repos/{OWNER}/demo/{}", list.path),
                body,
            )
            .await;
        assert_eq!(status, 201, "{} for {person}: {created}", list.path);
        let rule = &created["id"];
        let admitted = created[list.field]
            .as_array()
            .unwrap_or_else(|| panic!("{} is a list: {created}", list.field))
            .iter()
            .map(|user| user["user_id"].as_i64().expect("an id"))
            .collect();
        let (status, body) = self
            .send(
                Method::DELETE,
                &format!("/repos/{OWNER}/demo/{}/{rule}", list.path),
                Value::Null,
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "{}: {status} {body}",
            list.path
        );
        admitted
    }
}

struct AllowList {
    path: &'static str,
    field: &'static str,
    rule: Value,
}

fn allow_lists() -> [AllowList; 3] {
    [
        AllowList {
            path: "branches/protection",
            field: "allowed_push_users",
            rule: json!({ "branch_name": "main", "require_pr": true }),
        },
        AllowList {
            path: "tags/protection",
            field: "allowed_users",
            rule: json!({ "pattern": "v*" }),
        },
        AllowList {
            path: "actions/environments",
            field: "allowed_approvers",
            rule: json!({ "name": "production", "protected": true, "required_approvals": 1 }),
        },
    ]
}

#[tokio::test]
async fn digits_on_an_allow_list_are_a_name_and_a_marked_number_is_an_id() {
    let fixture = Fixture::new().await;
    for list in allow_lists() {
        assert_eq!(
            fixture.admitted(&list, "12345").await,
            [fixture.named],
            "{}: the name let in somebody else",
            list.path
        );
        assert_eq!(
            fixture.admitted(&list, "#12345").await,
            [NUMBER],
            "{}: the id let in somebody else",
            list.path
        );
    }
}

/// A number that is nobody's name is refused by it. It must not fall back to the
/// account with that id, which would bring the mix-up back.
#[tokio::test]
async fn digits_nobody_is_called_admit_nobody() {
    let fixture = Fixture::new().await;
    let id = fixture.named.to_string();
    for list in allow_lists() {
        let mut body = list.rule.clone();
        body[list.field] = json!([id]);
        let (status, body) = fixture
            .send(
                Method::POST,
                &format!("/repos/{OWNER}/demo/{}", list.path),
                body,
            )
            .await;
        assert_eq!(status, 400, "{}: {body}", list.path);
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&id), "{}: {message}", list.path);
    }
}

#[tokio::test]
async fn an_issue_goes_to_the_account_that_is_called_so() {
    let fixture = Fixture::new().await;
    for user_id in [fixture.named, NUMBER] {
        let (status, body) = fixture
            .send(
                Method::POST,
                &format!("/repos/{OWNER}/demo/collaborators"),
                json!({ "user_id": user_id, "permission": "write" }),
            )
            .await;
        assert_eq!(status, 201, "baseline: {body}");
    }
    let (status, issue) = fixture
        .send(
            Method::POST,
            &format!("/repos/{OWNER}/demo/issues"),
            json!({ "title": "for whom" }),
        )
        .await;
    assert_eq!(status, 201, "baseline: {issue}");
    let path = format!("/repos/{OWNER}/demo/issues/{}", issue["number"]);

    for (person, expected) in [("12345", fixture.named), ("#12345", NUMBER)] {
        let (status, body) = fixture
            .send(Method::PATCH, &path, json!({ "assignee": person }))
            .await;
        assert_eq!(status, 200, "{person}: {body}");
        assert_eq!(body["assignee_id"], expected, "{person}: {body}");
    }
}

/// The bodies that have a field for each: the forms send a typed name as
/// `username`, and both fields mean what they are called.
#[tokio::test]
async fn a_username_field_takes_digits_for_a_name() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture
        .send(Method::POST, "/orgs", json!({ "name": "digits-org" }))
        .await;
    assert_eq!(status, 201, "baseline: {body}");
    let (status, team) = fixture
        .send(
            Method::POST,
            "/orgs/digits-org/teams",
            json!({ "name": "crew", "permission": "read" }),
        )
        .await;
    assert_eq!(status, 201, "baseline: {team}");

    for path in [
        format!("/repos/{OWNER}/demo/collaborators"),
        "/orgs/digits-org/members".to_string(),
        format!("/orgs/digits-org/teams/{}/members", team["id"]),
    ] {
        for (person, expected) in [
            (json!({ "username": "12345" }), fixture.named),
            (json!({ "user_id": NUMBER }), NUMBER),
        ] {
            let (status, body) = fixture.send(Method::POST, &path, person).await;
            assert_eq!(status, 201, "{path}: {body}");
            assert_eq!(body["user_id"], expected, "{path}: {body}");
        }
    }
}
