//! A push whose `pre-push` hook uploads LFS objects (card_31e71050f8de).
//!
//! Git opens `git-receive-pack`, reads the refs, and only then runs the hook;
//! git-lfs sends every new object from there. The server gave the first command
//! of the push `git_stream_secs` and closed the channel after that, with the
//! upload still running beside it: every object arrived and the branch did not
//! move.

use std::time::Duration;

use russh::{Channel, ChannelMsg};

use crate::common::Client;
use crate::ssh_failure_semantics_tests::{authenticated_session, fixture_with, Fixture};

/// `git_stream_secs` here: how long a push may be silent.
const WINDOW: Duration = Duration::from_secs(3);

const LINE: &str = "one more line of a large object\n";
const LINES: usize = 10;
/// SHA-256 of [`LINE`] taken [`LINES`] times.
const OID: &str = "bffa4f1ab2a329b2f3d1de63019a878411f1d0182a167599023e73163a527c06";

fn packet(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

async fn server() -> (Fixture, Client) {
    let fixture = fixture_with(|config| config.git_stream_timeout_secs = WINDOW.as_secs()).await;
    let session = authenticated_session(&fixture.server, fixture.owner_key.clone()).await;
    (fixture, session)
}

/// Read until `wanted` has been said, or the server ends the session.
pub(crate) async fn hear(
    channel: &mut Channel<russh::client::Msg>,
    wanted: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut said = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { data })) => said.extend_from_slice(data.as_ref()),
            Ok(None | Some(ChannelMsg::Close | ChannelMsg::ExitStatus { .. })) => {
                return Err(format!(
                    "the server ended the session after {:?}",
                    String::from_utf8_lossy(&said)
                ))
            }
            Ok(Some(_)) => continue,
            Err(_) => return Err("the server neither answered nor ended the session".to_string()),
        }
        if String::from_utf8_lossy(&said).contains(wanted) {
            return Ok(());
        }
    }
}

/// `git-receive-pack` at the point where git runs the `pre-push` hook: the refs
/// are read and no command has been sent.
pub(crate) async fn open_push(session: &Client) -> Channel<russh::client::Msg> {
    let mut push = session.channel_open_session().await.unwrap();
    push.exec(
        true,
        "git-receive-pack '/ssh-failure-owner/private-repo.git'",
    )
    .await
    .unwrap();
    hear(&mut push, "capabilities^{}").await.unwrap();
    push
}

/// A `git-lfs-transfer` session that has announced the object and sent none of
/// its bytes.
async fn open_upload(session: &Client) -> Channel<russh::client::Msg> {
    let mut upload = session.channel_open_session().await.unwrap();
    upload
        .exec(
            true,
            "git-lfs-transfer '/ssh-failure-owner/private-repo.git' upload",
        )
        .await
        .unwrap();
    hear(&mut upload, "locking").await.unwrap();
    let version = format!("{}0000", packet("version 1\n"));
    upload.data(version.as_bytes()).await.unwrap();
    hear(&mut upload, "status 200").await.unwrap();
    let request = format!(
        "{}{}0001",
        packet(&format!("put-object {OID}\n")),
        packet(&format!("size={}\n", LINE.len() * LINES))
    );
    upload.data(request.as_bytes()).await.unwrap();
    upload
}

/// The commands and the pack of a push that creates `main`, and its commit.
pub(crate) fn push_of_one_commit() -> (Vec<u8>, String) {
    push_of_one_commit_with(b"")
}

/// The same with a file in the commit.
pub(crate) fn push_of_one_commit_with(file: &[u8]) -> (Vec<u8>, String) {
    let worktree = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(worktree.path()))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout
    };
    git(&["init", "-q", "--initial-branch=main"]);
    git(&["config", "user.name", "Pusher"]);
    git(&["config", "user.email", "pusher@example.com"]);
    std::fs::write(worktree.path().join("file"), file).unwrap();
    git(&["add", "file"]);
    git(&["commit", "-q", "-m", "after the upload"]);
    let tip = String::from_utf8(git(&["rev-parse", "HEAD"])).unwrap();
    let tip = tip.trim().to_string();
    let command = format!("{} {tip} refs/heads/main\0report-status\n", "0".repeat(40));
    let mut request = format!("{}0000", packet(&command)).into_bytes();
    request.extend_from_slice(&git(&["pack-objects", "-q", "--all", "--stdout"]));
    (request, tip)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_waits_for_as_long_as_its_objects_are_uploaded() {
    let (fixture, session) = server().await;
    let (request, tip) = push_of_one_commit();
    let mut push = open_push(&session).await;

    let started = tokio::time::Instant::now();
    let mut upload = open_upload(&session).await;
    for _ in 0..LINES {
        tokio::time::sleep(WINDOW / 5).await;
        upload.data(packet(LINE).as_bytes()).await.unwrap();
    }
    upload.data(&b"0000"[..]).await.unwrap();
    hear(&mut upload, "status 200").await.unwrap();
    assert!(
        started.elapsed() > WINDOW + WINDOW / 2,
        "the upload must outlast the window of a silent push"
    );

    if let Err(error) = push.data(request.as_slice()).await {
        panic!("the push was closed while its objects were being uploaded: {error}");
    }
    if let Err(error) = hear(&mut push, "ok refs/heads/main").await {
        panic!("the push behind an upload longer than its window: {error}");
    }
    let bare = fixture
        .repo_root
        .join("ssh-failure-owner")
        .join("private-repo.git");
    assert_eq!(
        std::fs::read_to_string(bare.join("refs/heads/main"))
            .unwrap()
            .trim(),
        tip
    );
}

/// How long the server keeps a push that never says anything.
async fn silence_ends(push: &mut Channel<russh::client::Msg>) -> Duration {
    let started = tokio::time::Instant::now();
    let ended = hear(push, "no server says this").await.unwrap_err();
    assert!(ended.contains("ended the session"), "{ended}");
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_push_with_no_upload_beside_it_is_still_closed() {
    let (_fixture, session) = server().await;
    let mut push = open_push(&session).await;
    let kept = silence_ends(&mut push).await;
    assert!(kept < WINDOW * 4, "kept for {kept:?}");
}

/// An upload that is open and brings nothing is no reason to wait. The session
/// of it lives on: the idle watchdog has thirty seconds here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_that_brings_nothing_does_not_hold_a_push() {
    let (_fixture, session) = server().await;
    let mut push = open_push(&session).await;
    let mut upload = open_upload(&session).await;
    upload.data(packet(LINE).as_bytes()).await.unwrap();
    let kept = silence_ends(&mut push).await;
    assert!(kept < WINDOW * 4, "kept for {kept:?}");
    for _ in 1..LINES {
        upload.data(packet(LINE).as_bytes()).await.unwrap();
    }
    upload.data(&b"0000"[..]).await.unwrap();
    hear(&mut upload, "status 200").await.unwrap();
}
