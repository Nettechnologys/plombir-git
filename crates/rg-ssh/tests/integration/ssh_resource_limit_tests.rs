//! card_b14a241b1e18: what one SSH client can make this server hold.
//!
//! One authenticated connection used to accept any number of session channels
//! and run a git process behind each; the git sessions it started counted
//! against nothing the HTTP transport knew about. The deadline before
//! authentication and the per-source connection bound are in-crate tests
//! (`rg-ssh/src/lib.rs`), where the limits can be shortened.

use std::sync::Arc;
use std::time::{Duration, Instant};

use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg};
use russh::ChannelMsg;
use sea_orm::Set;

use crate::common::{self, AcceptAnyServer, TestSshServer};
use crate::ssh_push_waits_for_lfs_tests::{hear, push_of_one_commit};

mod held_git {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/support/held_git.rs"
    ));
}

struct Fixture {
    dir: tempfile::TempDir,
    owner_id: i64,
    key: Arc<PrivateKey>,
    server: TestSshServer,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        "ssh-limits-owner",
        "ssh-limits-owner@example.com",
        "",
        "SSH Limits Owner",
    )
    .await
    .unwrap();
    let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
    let openssh = key.public_key().to_openssh().unwrap();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(owner.id),
            title: Set("limits".to_string()),
            public_key: Set(openssh),
            fingerprint: Set(fingerprint),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();
    let repo_root = dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, owner.id, "repo", None, true, &repo_root, None)
        .await
        .unwrap();
    let server = common::spawn_ssh_server(rg_ssh::SshServerConfig {
        host_key_path: dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root,
        db_write: db.clone(),
        db,
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    })
    .await;
    Fixture {
        dir,
        owner_id: owner.id,
        key,
        server,
    }
}

async fn authenticated(fixture: &Fixture) -> russh::client::Handle<AcceptAnyServer> {
    let mut session = fixture.server.connect().await;
    assert!(session
        .authenticate_publickey("git", PrivateKeyWithHashAlg::new(fixture.key.clone(), None))
        .await
        .unwrap()
        .success());
    session
}

/// The N+1-th channel on one connection is refused, and the connection
/// itself stays up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_connection_cannot_open_channels_without_end() {
    let fixture = fixture().await;
    let session = authenticated(&fixture).await;

    let mut open = Vec::new();
    let refused_at = loop {
        match session.channel_open_session().await {
            Ok(channel) => open.push(channel),
            Err(_) => break open.len(),
        }
        assert!(
            open.len() < 256,
            "256 channels on one connection were accepted: there is no bound"
        );
    };
    assert!(
        refused_at >= 4,
        "the bound must leave room for ordinary multiplexing, refused at {refused_at}"
    );

    // Closing one gives its place back.
    let channel = open.pop().unwrap();
    channel.close().await.unwrap();
    let mut reopened = None;
    for _ in 0..50 {
        if let Ok(channel) = session.channel_open_session().await {
            reopened = Some(channel);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(reopened.is_some(), "a closed channel's place came back");
}

/// A git exec that finds no place in the limiter the HTTP transport shares is
/// a failed command with the reason on stderr — no git process is started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_git_exec_beyond_the_shared_ceiling_is_refused() {
    let fixture = fixture().await;
    let mut held = Vec::new();
    while let Ok(permit) = rg_core::git_sessions::global().try_acquire(None) {
        held.push(permit);
    }

    let session = authenticated(&fixture).await;
    let mut channel = session.channel_open_session().await.unwrap();
    channel
        .exec(true, "git-upload-pack '/ssh-limits-owner/repo.git'")
        .await
        .unwrap();

    let mut stderr = Vec::new();
    let mut exit_status = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while let Some(message) = tokio::time::timeout_at(deadline, channel.wait())
        .await
        .expect("SSH exec response timed out")
    {
        match message {
            ChannelMsg::ExtendedData { ext: 1, data } => stderr.extend_from_slice(&data),
            ChannelMsg::ExitStatus {
                exit_status: status,
            } => exit_status = Some(status),
            ChannelMsg::Data { .. } => panic!("a git process answered despite the full limiter"),
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    let stderr = String::from_utf8(stderr).unwrap();
    assert_eq!(exit_status, Some(1));
    assert!(stderr.contains("try again"), "{stderr:?}");
    drop(held);
}

/// Start `git-lfs-transfer` on a channel of its own.
async fn lfs_session(
    session: &russh::client::Handle<AcceptAnyServer>,
) -> Result<russh::Channel<russh::client::Msg>, String> {
    let command = "git-lfs-transfer '/ssh-limits-owner/repo.git' download";
    started(session, command, "version=1").await
}

/// Start `service` on a channel of its own and leave it at its first words, the
/// refs it advertises.
async fn git_session(
    session: &russh::client::Handle<AcceptAnyServer>,
    service: &str,
) -> Result<russh::Channel<russh::client::Msg>, String> {
    let command = format!("{service} '/ssh-limits-owner/repo.git'");
    started(session, &command, "").await
}

/// Run `command` on a channel of its own: the channel once the server speaks the
/// protocol on it and has said `ready`, or what it said instead.
async fn started(
    session: &russh::client::Handle<AcceptAnyServer>,
    command: &str,
    ready: &str,
) -> Result<russh::Channel<russh::client::Msg>, String> {
    let mut channel = session.channel_open_session().await.unwrap();
    channel.exec(true, command).await.unwrap();
    let mut said = String::new();
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(20), channel.wait())
            .await
            .unwrap_or_else(|_| panic!("the server says nothing to {command}"));
        match message {
            Some(ChannelMsg::Data { data }) => {
                said.push_str(&String::from_utf8_lossy(&data));
                if said.contains(ready) {
                    return Ok(channel);
                }
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                said.push_str(&String::from_utf8_lossy(&data));
            }
            None | Some(ChannelMsg::Close) => return Err(said),
            Some(_) => {}
        }
    }
}

/// W9E-R1: a `git-lfs-transfer` session may rest for hours, and one account
/// could hold as many as it opened connections for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_account_cannot_hold_lfs_sessions_without_end() {
    let fixture = fixture().await;
    let mut connections = Vec::new();
    let mut held = Vec::new();
    let refusal = 'held: loop {
        let connection = authenticated(&fixture).await;
        for _ in 0..16 {
            match lfs_session(&connection).await {
                Ok(channel) => held.push(channel),
                Err(refusal) => break 'held refusal,
            }
        }
        connections.push(connection);
        assert!(
            held.len() < 200,
            "200 LFS sessions of one account were accepted: there is no bound"
        );
    };
    assert!(refusal.contains("as many git operations"), "{refusal:?}");
    // git-lfs runs eight workers for a push.
    assert!(
        held.len() >= 8 * 8,
        "the bound must leave room for several pushes at once, refused at {}",
        held.len()
    );

    // One that ends gives its place back.
    held.pop().unwrap().close().await.unwrap();
    let connection = authenticated(&fixture).await;
    let mut started = Err(String::new());
    for _ in 0..50 {
        started = lfs_session(&connection).await;
        if started.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if let Err(refusal) = started {
        panic!("the place of a session that ended did not come back: {refusal}");
    }
}

/// Every place one account may hold among the git sessions.
fn share_of(account: i64) -> Vec<rg_core::git_sessions::GitSessionPermit> {
    let source = rg_core::git_sessions::SessionSource::of(Some(account), None);
    std::iter::from_fn(|| rg_core::git_sessions::global().try_acquire(source).ok()).collect()
}

/// W10C-N1: a push waits for as long as its `pre-push` hook uploads, and no
/// `git` runs for it meanwhile. It held a place among the git sessions all that
/// time, so a few long uploads shut their account out of its own repositories.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_that_waits_leaves_its_account_a_place_for_a_clone() {
    let fixture = fixture().await;
    let mut share = share_of(fixture.owner_id);
    drop(share.pop().expect("one place is left to the account"));

    let session = authenticated(&fixture).await;
    let _push = git_session(&session, "git-receive-pack")
        .await
        .expect("a push of an account with a free place");
    if let Err(refusal) = git_session(&session, "git-upload-pack").await {
        panic!("a clone beside a push that waits: {refusal}");
    }
}

/// The place is asked for once the client has sent its commands: one that finds
/// none is told so in the report `git push` prints, and moves no ref.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_that_finds_no_place_is_told_to_try_again() {
    let fixture = fixture().await;
    let session = authenticated(&fixture).await;
    let (request, tip) = push_of_one_commit();
    let main = fixture
        .dir
        .path()
        .join("repos/ssh-limits-owner/repo.git/refs/heads/main");

    let mut push = git_session(&session, "git-receive-pack").await.unwrap();
    let held: Vec<_> =
        std::iter::from_fn(|| rg_core::git_sessions::global().try_acquire(None).ok()).collect();
    push.data(request.as_slice()).await.unwrap();
    if let Err(said) = hear(&mut push, "try again").await {
        panic!("a push into a server with no place left: {said}");
    }
    assert!(!main.exists(), "a push without a place moved its ref");

    drop(held);
    let mut push = git_session(&session, "git-receive-pack").await.unwrap();
    push.data(request.as_slice()).await.unwrap();
    hear(&mut push, "ok refs/heads/main").await.unwrap();
    assert_eq!(std::fs::read_to_string(&main).unwrap().trim(), tip);
}

/// What waits runs nothing, but it is a channel and a connection: it is counted
/// apart from the sessions that run a git process, and has an end too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_account_cannot_hold_waiting_pushes_without_end() {
    let fixture = fixture().await;
    let _share = share_of(fixture.owner_id);
    let mut connections = Vec::new();
    let mut waiting = Vec::new();
    let refusal = 'waiting: loop {
        let connection = authenticated(&fixture).await;
        for _ in 0..16 {
            match git_session(&connection, "git-receive-pack").await {
                Ok(channel) => waiting.push(channel),
                Err(refusal) => break 'waiting refusal,
            }
        }
        connections.push(connection);
        assert!(
            waiting.len() < 200,
            "200 waiting pushes of one account were accepted: there is no bound"
        );
    };
    assert!(refusal.contains("as many git operations"), "{refusal:?}");
    assert!(
        waiting.len() >= 16,
        "an account whose git sessions are all at work may have only {} pushes waiting",
        waiting.len()
    );
}

/// How a client goes away.
#[derive(Clone, Copy, Debug)]
enum Goodbye {
    /// It closes the channel of the command and keeps the connection.
    Channel,
    Connection,
}

async fn say(
    goodbye: Goodbye,
    session: &russh::client::Handle<AcceptAnyServer>,
    channel: &russh::Channel<russh::client::Msg>,
) {
    match goodbye {
        Goodbye::Channel => channel.close().await.unwrap(),
        Goodbye::Connection => session
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await
            .unwrap(),
    }
}

/// W14F2-N1: while git checks what a fetch asks for nothing is read from the
/// client and nothing written to it, so nobody saw it leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fetch_ends_with_its_client() {
    let fixture = fixture().await;
    let bare = fixture.dir.path().join("repos/ssh-limits-owner/repo.git");
    let (request, older) = push_of_one_commit();
    let session = authenticated(&fixture).await;
    let mut push = git_session(&session, "git-receive-pack").await.unwrap();
    push.data(request.as_slice()).await.unwrap();
    hear(&mut push, "ok refs/heads/main").await.unwrap();
    // A commit on top of it, so that no advertisement names the first any more.
    let git = |args: &[&str]| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(&bare))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    };
    let tree = format!("{older}^{{tree}}");
    let newer = git(&[
        "-c",
        "user.name=Fetch test",
        "-c",
        "user.email=fetch@example.invalid",
        "commit-tree",
        "-p",
        &older,
        "-m",
        "newer",
        &tree,
    ]);
    git(&["update-ref", "refs/heads/main", &newer]);

    let want = format!("want {older} side-band-64k ofs-delta\n");
    let request = format!("{:04x}{want}00000009done\n", want.len() + 4);
    // The push gives its place back a moment after its report.
    let mut share = 0;
    for _ in 0..20 {
        share = share.max(share_of(fixture.owner_id).len());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for goodbye in [Goodbye::Channel, Goodbye::Connection] {
        let mut git = held_git::HeldGit::new(&bare);
        let session = authenticated(&fixture).await;
        let fetch = git_session(&session, "git-upload-pack").await.unwrap();
        fetch.data(request.as_bytes()).await.unwrap();
        git.is_reached().await;
        assert!(!git.has_ended(), "{goodbye:?}");
        assert_eq!(share_of(fixture.owner_id).len(), share - 1, "{goodbye:?}");

        say(goodbye, &session, &fetch).await;
        let left = Instant::now();
        while !git.has_ended() || share_of(fixture.owner_id).len() < share {
            assert!(
                left.elapsed() < Duration::from_secs(5),
                "{goodbye:?}: git has ended: {}, places free: {} of {share}",
                git.has_ended(),
                share_of(fixture.owner_id).len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        println!("{goodbye:?}: over {:?} after the client", left.elapsed());
        git.release();
    }
}

/// A push the server has all of is finished, whoever is left to hear of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_finished_without_its_client() {
    for goodbye in [Goodbye::Channel, Goodbye::Connection] {
        let fixture = fixture().await;
        let bare = fixture.dir.path().join("repos/ssh-limits-owner/repo.git");
        let main = bare.join("refs/heads/main");
        let (request, tip) = push_of_one_commit();
        let session = authenticated(&fixture).await;
        let push = git_session(&session, "git-receive-pack").await.unwrap();
        let mut git = held_git::HeldGit::new(&bare);
        push.data(request.as_slice()).await.unwrap();
        git.is_reached().await;

        say(goodbye, &session, &push).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!git.has_ended() && !main.exists(), "{goodbye:?}");
        git.release();
        let released = Instant::now();
        while !main.exists() {
            assert!(
                released.elapsed() < Duration::from_secs(20),
                "{goodbye:?}: the push was given up"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::read_to_string(&main).unwrap().trim(), tip);
    }
}
