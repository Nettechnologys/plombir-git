//! card_444288887c81: anonymous Smart-HTTP fetches draw on the same bounded
//! pool of git sessions as everything else.
//!
//! Each test gives its server a pool of its own, fills it — or one source's
//! share of it — by hand and then asks over HTTP. Filling the process-wide
//! pool instead made these tests refuse each other's fetches, and every
//! other git-over-HTTP test's, whenever `cargo test` ran them side by side in
//! one process.

use std::net::SocketAddr;

use rg_core::git_sessions::{GitSessionLimiter, GitSessionPermit, SessionSource};

use crate::common::{
    build_test_app_state_with, create_repo, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

/// A server with a pool of its own, and that pool.
async fn spawn_with_connect_info() -> (String, &'static GitSessionLimiter) {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let pool: &'static GitSessionLimiter = Box::leak(Box::new(GitSessionLimiter::new(4, 2)));
    let app = rg_http::create_router_for_test(build_test_app_state_with(
        db,
        repo_root,
        StateOverrides {
            git_sessions: Some(pool),
            ..Default::default()
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    wait_for_listener(&addr.to_string()).await;
    (format!("http://{addr}"), pool)
}

/// An anonymous v2 fetch of a public repository: a flush, nothing wanted.
async fn anonymous_fetch(base: &str, path: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/{path}/git-upload-pack"))
        .header("Git-Protocol", "version=2")
        .header("Content-Type", "application/x-git-upload-pack-request")
        .body("0000")
        .send()
        .await
        .unwrap()
}

/// Take every place `source` may have, and hand them back on drop.
fn hold_all(pool: &GitSessionLimiter, source: Option<SessionSource>) -> Vec<GitSessionPermit> {
    let mut held = Vec::new();
    while let Ok(permit) = pool.try_acquire(source) {
        held.push(permit);
    }
    assert!(!held.is_empty());
    held
}

async fn assert_busy(response: reqwest::Response) {
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("5"),
        "a busy server says when to come back"
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("try again"), "{body}");
}

#[tokio::test]
async fn a_fetch_beyond_the_server_ceiling_is_refused_before_git_starts() {
    let (base, pool) = spawn_with_connect_info().await;
    let owner = "sessions_full";
    let token = register_user(&base, owner, "sessions_full@example.com", "Qz7$wRtm").await;
    create_repo(&base, &token, "public").await;
    let path = format!("{owner}/public");

    assert!(anonymous_fetch(&base, &path).await.status().is_success());

    let held = hold_all(pool, None);
    assert_busy(anonymous_fetch(&base, &path).await).await;

    drop(held);
    assert!(
        anonymous_fetch(&base, &path).await.status().is_success(),
        "the places come back once the sessions holding them end"
    );
}

/// One anonymous address cannot take the whole pool: once it holds its share,
/// it is refused while an authenticated client is still served.
#[tokio::test]
async fn one_anonymous_address_is_held_to_its_share() {
    let (base, pool) = spawn_with_connect_info().await;
    let owner = "sessions_share";
    let token = register_user(&base, owner, "sessions_share@example.com", "Qz7$wRtm").await;
    create_repo(&base, &token, "public").await;
    let path = format!("{owner}/public");

    let loopback = SessionSource::of(None, Some("127.0.0.1".parse().unwrap()));
    let _held = hold_all(pool, loopback);
    assert_busy(anonymous_fetch(&base, &path).await).await;

    let authenticated = reqwest::Client::new()
        .post(format!("{base}/{path}/git-upload-pack"))
        .bearer_auth(&token)
        .header("Git-Protocol", "version=2")
        .header("Content-Type", "application/x-git-upload-pack-request")
        .body("0000")
        .send()
        .await
        .unwrap();
    assert!(
        authenticated.status().is_success(),
        "another source is still served: {}",
        authenticated.status()
    );
}
