//! A client that is gone without saying so lets go of its socket.
//!
//! A closed laptop or a lost network sends no FIN. With nothing to push, the
//! server had no way to learn of it: the socket kept its place under
//! `[server].max_http_connections` until a restart (card_b0625a3899b4).

use std::time::Duration;

use futures::StreamExt;
use tokio_tungstenite::tungstenite::Message;

use crate::common::ws::{handshake_request, stays_open_and_silent, Socket};
use crate::common::{
    register_full, spawn_test_app_with_overrides, spawn_test_app_with_state, StateOverrides,
};

async fn open(base: &str, path: &str, token: &str) -> Socket {
    let (mut socket, _) =
        tokio_tungstenite::connect_async(handshake_request(base, path, Some(token)))
            .await
            .expect("the caller may open this socket");
    let welcome = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("a greeting")
        .expect("an open socket")
        .expect("a readable frame");
    assert!(matches!(welcome, Message::Text(_)), "{welcome:?}");
    socket
}

#[tokio::test]
async fn a_client_that_answers_no_ping_is_disconnected_and_a_silent_one_is_not() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        ws_session_recheck_secs: Some(1),
        ..Default::default()
    })
    .await;
    let (token, user_id) = register_full(&base, "ws_lost", "ws_lost@example.com").await;
    let (_, job_id) = crate::job_websocket_tests::create_job_in_repo(
        &base, &db, &token, user_id, "lost-ws", true,
    )
    .await;

    for path in [
        "/api/v1/ws/notifications".to_owned(),
        format!("/api/v1/ws/job/{job_id}"),
    ] {
        let mut lost = open(&base, &path, &token).await;
        let mut silent = open(&base, &path, &token).await;

        // The library answers a ping while the socket is read, so the one that
        // nobody reads for these seconds is a client that is gone.
        assert!(
            stays_open_and_silent(&mut silent, Duration::from_secs(4)).await,
            "{path}: a client that only listens was disconnected"
        );
        let ended = tokio::time::timeout(Duration::from_millis(500), async {
            while let Some(Ok(frame)) = lost.next().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
        assert!(
            ended.is_ok(),
            "{path}: the socket of a client that is gone is still open"
        );
    }
}

/// Every open job log looks again whenever somebody loses access to anything.
/// That happens at any time, twice in a row as well, and asks nothing of a
/// client who has had no time to answer.
#[tokio::test]
async fn somebody_losing_access_does_not_disconnect_the_others() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (token, user_id) = register_full(&base, "ws_other", "ws_other@example.com").await;
    let (_, job_id) = crate::job_websocket_tests::create_job_in_repo(
        &base, &db, &token, user_id, "other-ws", true,
    )
    .await;
    let mut socket = open(&base, &format!("/api/v1/ws/job/{job_id}"), &token).await;

    for _ in 0..3 {
        state.notification_hub.access_changed();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    assert!(
        stays_open_and_silent(&mut socket, Duration::from_secs(1)).await,
        "a client was disconnected because somebody else lost access"
    );
}
