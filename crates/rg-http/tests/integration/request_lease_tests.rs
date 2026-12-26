//! card_a103c0da4123 at the HTTP boundary: a client that hangs up in the middle
//! of an LFS upload, or of "Sync now", does not lock out its own next attempt.
//!
//! An upload answered `503` for 15 minutes and a mirror `409` for 6 hours,
//! because the request had taken a lease in the database and was dropped before
//! it gave it back.

use std::future::Future;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

use crate::common::{create_repo, register_full, spawn_test_app_with_state};

const OWNER: &str = "lease_client";

/// How often a test tries to cut a request that may be over sooner.
const ATTEMPTS: usize = 50;

/// Send `request` and hang up once `begun` says so. The request stands still
/// while `begun` looks, so what it saw is where the request was cut.
///
/// `false` when it was answered first: its work goes on without it, or took and
/// gave back its lease within one poll. That says nothing about a request that
/// is cut, so a test sends another one.
async fn cut_short<B, F>(state: &rg_http::AppState, request: Request<Body>, begun: B) -> bool
where
    B: Fn() -> F,
    F: Future<Output = bool>,
{
    let mut response = Box::pin(rg_http::create_router_for_test(state.clone()).oneshot(request));
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if futures::poll!(response.as_mut()).is_ready() {
                return false;
            }
            if begun().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the request neither took its lease nor was answered")
}

#[tokio::test]
async fn an_lfs_upload_works_right_after_one_that_hung_up() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (token, _) = register_full(&base, OWNER, "lease-client@example.com").await;
    let repo_id = create_repo(&base, &token, "assets").await;
    let mut attempts = 0..ATTEMPTS;
    let (payload, path) = loop {
        let attempt = attempts
            .next()
            .expect("every upload was answered before it could be cut short");
        // An object of its own: one that is stored is not stored again.
        let payload = format!("the client hangs up while this is being stored: {attempt}");
        let oid = hex::encode(Sha256::digest(&payload));
        let path = format!("/api/v1/repos/{OWNER}/assets/lfs/objects/{oid}");
        let request = Request::put(path.as_str())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(payload.clone()))
            .unwrap();
        let cut = cut_short(&state, request, || async {
            rg_db::ops::lfs_object_ops::find_by_repo_and_oid(&db, repo_id, &oid)
                .await
                .unwrap()
                .is_some_and(|object| object.publisher_token.is_some())
        })
        .await;
        if cut {
            break (payload, path);
        }
    };

    let client = reqwest::Client::new();
    let again = client
        .put(format!("{base}{path}"))
        .bearer_auth(&token)
        .body(payload.clone())
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .expect("the next upload waits for the one that hung up");
    assert_eq!(again.status(), 200, "{}", again.text().await.unwrap());
    let stored = client
        .get(format!("{base}{path}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200);
    assert_eq!(stored.bytes().await.unwrap().as_ref(), payload.as_bytes());
}

#[tokio::test]
async fn sync_now_works_again_after_a_client_that_hung_up() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (token, _) = register_full(&base, OWNER, "lease-client@example.com").await;
    let repo_id = create_repo(&base, &token, "mirrored").await;
    let client = reqwest::Client::new();
    let path = format!("/api/v1/repos/{OWNER}/mirrored/mirror");
    let created = client
        .post(format!("{base}{path}"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "url": "https://example.com/upstream.git",
            "username": "sync-bot",
            "password": "hunter2",
            "sync_interval_seconds": 3600,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "{}", created.text().await.unwrap());
    // A credential nobody can open ends the pass before it dials anybody. It
    // still takes the lease and records how it went.
    let stored = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
        .await
        .unwrap()
        .expect("the mirror row");
    let mut unreadable: rg_db::entities::mirror::ActiveModel = stored.into();
    unreadable.password_encrypted = sea_orm::Set(Some("hunter2".to_string()));
    sea_orm::ActiveModelTrait::update(unreadable, &db)
        .await
        .unwrap();

    let request = Request::post(format!("{path}/sync"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    // A pass that goes on without its client can be over before anybody looks.
    cut_short(&state, request, || async {
        rg_db::ops::mirror_ops::sync_lease_in_flight(
            &db,
            repo_id,
            chrono::Utc::now() - chrono::Duration::days(1),
        )
        .await
        .unwrap()
        .is_some()
    })
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let again = client
            .post(format!("{base}{path}/sync"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        let (status, body) = (again.status(), again.text().await.unwrap());
        if status == 200 {
            break;
        }
        assert!(
            status == 409 && tokio::time::Instant::now() < deadline,
            "\"Sync now\" is still refused after a client that hung up: {status} {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
