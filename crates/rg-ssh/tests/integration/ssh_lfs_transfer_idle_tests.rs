//! How long a `git-lfs-transfer` session may be silent (card_a257909bb053).
//!
//! git-lfs keeps eight sessions open for a push and asks for its objects a
//! hundred at a time. While one session carries a large object the others wait
//! for the next hundred, and that is the client at work. The idle watchdog
//! closed them, and git-lfs 3.4.1 does not open them again: a push of 151
//! objects ended with `write |1: broken pipe` and its branch unmoved.

use std::time::Duration;

use russh::{Channel, ChannelMsg};

use crate::ssh_failure_semantics_tests::{authenticated_session, fixture_with, Fixture};

const IDLE_SECS: u64 = 1;

fn packet(line: &str) -> String {
    format!("{:04x}{line}\n", line.len() + 5)
}

/// What the server sends until `wanted` is in it, or until it ends the session.
async fn answer(channel: &mut Channel<russh::client::Msg>, wanted: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut said = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { data })) => said.extend_from_slice(data.as_ref()),
            Ok(None | Some(ChannelMsg::Close | ChannelMsg::ExitStatus { .. })) => {
                return Err("the server ended the session".to_string())
            }
            Ok(Some(_)) => continue,
            Err(_) => return Err("the server is silent".to_string()),
        }
        if String::from_utf8_lossy(&said).contains(wanted) {
            return Ok(());
        }
    }
}

/// An upload session on a server that calls a stream idle after
/// [`IDLE_SECS`]. The other two values keep it open.
async fn upload_session() -> (Channel<russh::client::Msg>, crate::common::Client, Fixture) {
    let fixture = fixture_with(|config| config.git_idle_timeout_secs = IDLE_SECS).await;
    let session = authenticated_session(&fixture.server, fixture.owner_key.clone()).await;
    let mut channel = session.channel_open_session().await.unwrap();
    channel
        .exec(
            true,
            "git-lfs-transfer '/ssh-failure-owner/private-repo.git' upload",
        )
        .await
        .unwrap();
    answer(&mut channel, "locking").await.unwrap();
    (channel, session, fixture)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_may_wait_for_its_next_request_longer_than_the_idle_window() {
    let (mut channel, _session, _fixture) = upload_session().await;
    for request in ["version 1", "list-lock", "quit"] {
        tokio::time::sleep(Duration::from_secs(IDLE_SECS * 2)).await;
        let request_and_flush = format!("{}0000", packet(request));
        if let Err(error) = channel.data(request_and_flush.as_bytes()).await {
            panic!("`{request}` after a pause could not be sent: {error}");
        }
        if let Err(error) = answer(&mut channel, "status 200").await {
            panic!("`{request}` after a pause between requests: {error}");
        }
    }
}

/// The watchdog stays for a peer that goes silent in the middle of a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_goes_silent_inside_a_request_is_closed() {
    let (mut channel, _session, _fixture) = upload_session().await;
    let started = tokio::time::Instant::now();
    channel.data(packet("version 1").as_bytes()).await.unwrap();
    assert_eq!(
        answer(&mut channel, "status").await,
        Err("the server ended the session".to_string())
    );
    assert!(started.elapsed() < Duration::from_secs(IDLE_SECS + 10));
}
