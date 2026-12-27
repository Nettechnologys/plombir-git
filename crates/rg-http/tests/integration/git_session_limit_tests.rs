//! card_444288887c81: anonymous Smart-HTTP fetches draw on the same bounded
//! pool of git sessions as everything else.
//!
//! Each test gives its server a pool of its own, fills it — or one source's
//! share of it — by hand and then asks over HTTP. Filling the process-wide
//! pool instead made these tests refuse each other's fetches, and every
//! other git-over-HTTP test's, whenever `cargo test` ran them side by side in
//! one process.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use rg_core::git_sessions::{GitSessionLimiter, GitSessionPermit, SessionSource};

use crate::common::{
    build_test_app_state_with, create_repo, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

mod held_git {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/support/held_git.rs"
    ));
}

/// A server with a pool of its own, and that pool.
async fn spawn_with_connect_info() -> (String, &'static GitSessionLimiter) {
    let (base, pool, _) = spawn_with_repo_root().await;
    (base, pool)
}

/// The same, and where the server keeps its repositories.
async fn spawn_with_repo_root() -> (String, &'static GitSessionLimiter, std::path::PathBuf) {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let returned_repo_root = repo_root.clone();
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
    (format!("http://{addr}"), pool, returned_repo_root)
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
    let held = take_free(pool, source);
    assert!(!held.is_empty());
    held
}

/// The places `source` can have now.
fn take_free(pool: &GitSessionLimiter, source: Option<SessionSource>) -> Vec<GitSessionPermit> {
    std::iter::from_fn(|| pool.try_acquire(source).ok()).collect()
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

/// An archive is a git process for as long as the client takes to read it, and
/// anybody may ask for one of a public repository (card_a0ecc78d44d1).
#[tokio::test]
async fn an_archive_holds_a_place_until_it_is_read() {
    let (base, pool, repo_root) = spawn_with_repo_root().await;
    let owner = "sessions_archive";
    let token = register_user(&base, owner, "sessions_archive@example.com", "Qz7$wRtm").await;
    create_repo(&base, &token, "public").await;

    // More than the server and the connection hold for a client that does not
    // read, and nothing a compressor could make smaller.
    let mut x = 1_u32;
    let noise: Vec<u8> = (0..24 * 1024 * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect();
    let bare = repo_root.join(owner).join("public.git");
    let repo = rg_git::repository::open(&bare).unwrap();
    let tree = repo
        .write_object(gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: "noise".into(),
                oid: repo.write_blob(noise).unwrap().detach(),
            }],
        })
        .unwrap()
        .to_string();
    let git = |args: &[&str]| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(&bare))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    };
    let commit = git(&[
        "-c",
        "user.name=Archive test",
        "-c",
        "user.email=archive@example.invalid",
        "commit-tree",
        "-m",
        "noise",
        &tree,
    ]);
    git(&["update-ref", "refs/heads/main", &commit]);

    let archive = |format: &'static str| {
        reqwest::get(format!(
            "{base}/api/v1/repos/{owner}/public/archive/main.{format}"
        ))
    };
    // One address may hold two of the four places.
    let zip = archive("zip").await.unwrap();
    let tar = archive("tar.gz").await.unwrap();
    assert!(zip.status().is_success() && tar.status().is_success());
    assert_busy(archive("zip").await.unwrap()).await;
    let path = format!("{owner}/public");
    assert_busy(anonymous_fetch(&base, &path).await).await;

    // Read to its end, or given up: either way the place comes back.
    assert!(zip.bytes().await.unwrap().len() > 24 * 1024 * 1024);
    drop(tar);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while take_free(pool, None).len() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the places of finished archives are not given back");
    assert!(archive("zip").await.unwrap().status().is_success());
}

/// Two commits, the second on `main`: what no advertisement names, and what it
/// does.
fn two_commits(bare: &Path) -> (String, String) {
    let git = |args: &[&str]| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(bare))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    };
    let repo = rg_git::repository::open(bare).unwrap();
    let tree = repo
        .write_object(gix::objs::Tree::empty())
        .unwrap()
        .to_string();
    let identity = [
        "-c",
        "user.name=Fetch test",
        "-c",
        "user.email=fetch@example.invalid",
        "commit-tree",
        "-m",
        "one",
        &tree,
    ];
    let first = git(&identity);
    let second = git(&[&identity[..], &["-p", &first]].concat());
    git(&["update-ref", "refs/heads/main", &second]);
    (first, second)
}

fn pkt(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

/// W14F2-R2: git worked on for a client that had hung up, and held its place all
/// that time. Wherever a fetch is when that happens, both end with it.
#[tokio::test]
async fn a_fetch_ends_with_its_client() {
    let (base, pool, repo_root) = spawn_with_repo_root().await;
    let owner = "sessions_gone";
    let token = register_user(&base, owner, "sessions_gone@example.com", "Qz7$wRtm").await;
    create_repo(&base, &token, "public").await;
    let bare = repo_root.join(owner).join("public.git");
    let (older, tip) = two_commits(&bare);
    let loopback = SessionSource::of(None, Some("127.0.0.1".parse().unwrap()));
    let share = take_free(pool, loopback).len();

    let v1 = |want: &str| {
        let want = pkt(&format!("want {want} side-band-64k ofs-delta\n"));
        format!("{want}0000{}", pkt("done\n"))
    };
    let v2 = |lines: &[String]| {
        let lines: String = lines.iter().map(|line| pkt(line)).collect();
        format!("{}0001{lines}{}0000", pkt("command=fetch\n"), pkt("done\n"))
    };
    let want = |id: &str| format!("want {id}\n");
    for (at, protocol, request) in [
        // Nothing has been answered yet.
        ("the check of its wants, v1", "version=1", v1(&older)),
        (
            "the check of its wants, v2",
            "version=2",
            v2(&[want(&older)]),
        ),
        (
            "the listing of a date",
            "version=2",
            v2(&[want(&tip), "deepen-since 1\n".to_string()]),
        ),
        // The answer has begun, and waits for the pack.
        ("the pack, v1", "version=1", v1(&tip)),
        ("the pack, v2", "version=2", v2(&[want(&tip)])),
    ] {
        let mut git = held_git::HeldGit::new(&bare);
        let fetch = reqwest::Client::new()
            .post(format!("{base}/{owner}/public/git-upload-pack"))
            .header("Git-Protocol", protocol)
            .header("Content-Type", "application/x-git-upload-pack-request")
            .body(request)
            .send();
        let client = tokio::spawn(async move { fetch.await?.bytes().await });
        git.is_reached().await;
        assert!(!git.has_ended() && !client.is_finished(), "{at}");
        assert_eq!(take_free(pool, loopback).len(), share - 1, "{at}");

        client.abort();
        let hung_up = Instant::now();
        while !git.has_ended() || take_free(pool, loopback).len() < share {
            assert!(
                hung_up.elapsed() < Duration::from_secs(5),
                "{at}: git has ended: {}, places free: {} of {share}",
                git.has_ended(),
                take_free(pool, loopback).len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        println!("{at}: over {:?} after the client", hung_up.elapsed());
        git.release();
    }
}
