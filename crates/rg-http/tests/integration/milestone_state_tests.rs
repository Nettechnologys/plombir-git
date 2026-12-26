//! card_09b2665584ed: `milestones.state` is a free-form string column that the
//! listing filters on with exact equality, and both doors used to let a value
//! past that no reader can match.
//!
//! * `POST` stored whatever arrived (`state: Set(body.state.unwrap_or("open"))`),
//!   so `{"state":"clsoed"}` answered `201 Created` and produced a milestone
//!   that appears under neither `?state=open` nor `?state=closed` — it exists
//!   and cannot be reached.
//! * `PATCH` compared the value against the two it knew and had no `else`, so a
//!   typo answered `200 OK` with the milestone unchanged: validated, and the
//!   failure of that validation reacted to by nothing.

use crate::common::{
    create_issue, create_repo, register_full, spawn_test_app, spawn_test_app_with_state,
};

struct Fixture {
    token: String,
    url: String,
}

async fn setup(suffix: &str) -> Fixture {
    let base = spawn_test_app().await;
    let owner = format!("ms-{suffix}");
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.test")).await;
    let repo = format!("ms-{suffix}");
    create_repo(&base, &token, &repo).await;
    let url = format!("{base}/api/v1/repos/{owner}/{repo}/milestones");
    Fixture { token, url }
}

async fn list(fixture: &Fixture, state: Option<&str>) -> Vec<serde_json::Value> {
    let url = match state {
        Some(state) => format!("{}?state={state}", fixture.url),
        None => fixture.url.clone(),
    };
    reqwest::Client::new()
        .get(url)
        .bearer_auth(&fixture.token)
        .send()
        .await
        .expect("list milestones")
        .json::<serde_json::Value>()
        .await
        .expect("milestone listing is JSON")
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn a_milestone_cannot_be_created_in_a_state_no_listing_can_find() {
    let fixture = setup("create").await;
    let client = reqwest::Client::new();

    for typo in ["clsoed", "OPEN", "active", ""] {
        let resp = client
            .post(&fixture.url)
            .bearer_auth(&fixture.token)
            .json(&serde_json::json!({"title": "v1", "state": typo}))
            .send()
            .await
            .expect("create milestone");
        assert_eq!(
            resp.status(),
            400,
            "`state: {typo}` was accepted and stored verbatim"
        );
    }
    assert!(
        list(&fixture, None).await.is_empty(),
        "a refused create must leave no row behind"
    );

    // Both real states still work, and each one is reachable through the tab
    // that filters for it — which is the property the typo broke.
    for state in ["open", "closed"] {
        let resp = client
            .post(&fixture.url)
            .bearer_auth(&fixture.token)
            .json(&serde_json::json!({"title": format!("v-{state}"), "state": state}))
            .send()
            .await
            .expect("create milestone");
        assert_eq!(resp.status(), 201, "`state: {state}` was refused");
    }
    let default_state = client
        .post(&fixture.url)
        .bearer_auth(&fixture.token)
        .json(&serde_json::json!({"title": "v-default"}))
        .send()
        .await
        .expect("create milestone");
    assert_eq!(default_state.status(), 201, "state stays optional");

    assert_eq!(list(&fixture, Some("open")).await.len(), 2);
    assert_eq!(list(&fixture, Some("closed")).await.len(), 1);
    assert_eq!(list(&fixture, None).await.len(), 3);
}

#[tokio::test]
async fn an_unknown_state_on_update_is_refused_rather_than_dropped() {
    let fixture = setup("update").await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(&fixture.url)
        .bearer_auth(&fixture.token)
        .json(&serde_json::json!({"title": "v1"}))
        .send()
        .await
        .expect("create milestone")
        .json()
        .await
        .expect("created milestone is JSON");
    let id = created["id"]
        .as_i64()
        .expect("created milestone carries id");
    let one = format!("{}/{id}", fixture.url);

    for typo in ["clsoed", "closed ", "reopened"] {
        let resp = client
            .patch(&one)
            .bearer_auth(&fixture.token)
            .json(&serde_json::json!({"state": typo}))
            .send()
            .await
            .expect("update milestone");
        assert_eq!(
            resp.status(),
            400,
            "`state: {typo}` was answered 200 with nothing changed"
        );
    }

    let unchanged = list(&fixture, Some("open")).await;
    assert_eq!(unchanged.len(), 1, "a refused update must change nothing");

    let closed = client
        .patch(&one)
        .bearer_auth(&fixture.token)
        .json(&serde_json::json!({"state": "closed"}))
        .send()
        .await
        .expect("update milestone");
    assert_eq!(closed.status(), 200, "the real transition must still work");
    assert_eq!(list(&fixture, Some("closed")).await.len(), 1);
    assert!(list(&fixture, Some("open")).await.is_empty());
}

/// card_f31698df8e92: "Milestone closed" was sent when the last open issue of a
/// milestone was closed — with the milestone still open — and never when
/// somebody closed the milestone itself.
#[tokio::test]
async fn closing_a_milestone_is_announced_once_and_closing_its_last_issue_is_not() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (token, owner_id) = register_full(&base, "ms-owner", "ms-owner@example.test").await;
    let (_, watcher_id) = register_full(&base, "ms-watcher", "ms-watcher@example.test").await;
    let repo_id = create_repo(&base, &token, "plans").await;
    for user_id in [owner_id, watcher_id] {
        rg_db::ops::repo_watch_ops::set_watch_state(&db, user_id, repo_id, "watching")
            .await
            .expect("watch the repository");
    }
    let api = format!("{base}/api/v1/repos/ms-owner/plans");
    let client = reqwest::Client::new();
    let milestone: serde_json::Value = client
        .post(format!("{api}/milestones"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "v1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let milestone_id = milestone["id"].as_i64().expect("milestone id");
    let (_, number) = create_issue(&base, &token, "ms-owner", "plans", "the last one").await;

    let patch = |path: String, body: serde_json::Value| {
        let request = client
            .patch(format!("{api}/{path}"))
            .bearer_auth(&token)
            .json(&body)
            .send();
        async move { assert_eq!(request.await.unwrap().status(), 200, "{path} {body}") }
    };
    let announced = |user_id: i64| {
        let (db, tracker) = (db.clone(), state.delivery_tracker.clone());
        async move {
            tracker.close();
            tokio::time::timeout(std::time::Duration::from_secs(60), tracker.wait())
                .await
                .expect("the fan-out finishes");
            tracker.reopen();
            rg_db::ops::notification_ops::list_notifications_paginated(&db, user_id, false, 0, 100)
                .await
                .expect("list notifications")
                .0
                .into_iter()
                .filter(|notification| notification.event_type == "milestone")
                .count()
        }
    };

    let issue = format!("issues/{number}");
    patch(
        issue.clone(),
        serde_json::json!({"milestone_id": milestone_id}),
    )
    .await;
    patch(issue, serde_json::json!({"state": "closed"})).await;
    assert_eq!(
        announced(watcher_id).await,
        0,
        "the milestone is still open"
    );

    let milestone = format!("milestones/{milestone_id}");
    for body in [
        serde_json::json!({"title": "v1.0"}),
        serde_json::json!({"state": "closed"}),
        // Said again, and edited while closed: nothing happened to it.
        serde_json::json!({"state": "closed"}),
        serde_json::json!({"description": "shipped", "state": "closed"}),
    ] {
        patch(milestone.clone(), body).await;
    }
    assert_eq!(announced(watcher_id).await, 1);
    assert_eq!(
        announced(owner_id).await,
        0,
        "whoever closed it is not told about it"
    );
}
