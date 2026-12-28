//! card_444288887c81: anonymous Smart-HTTP fetches draw on the same bounded
//! pool of git sessions as everything else.
//!
//! Each test gives its server a pool of its own, fills it — or one source's
//! share of it — by hand and then asks over HTTP. Filling the process-wide
//! pool instead made these tests refuse each other's fetches, and every
//! other git-over-HTTP test's, whenever `cargo test` ran them side by side in
//! one process.

use std::path::Path;
use std::time::{Duration, Instant};

use rg_core::git_sessions::{GitBodyRoom, GitSessionLimiter, GitSessionPermit, SessionSource};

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
    let pool: &'static GitSessionLimiter = Box::leak(Box::new(GitSessionLimiter::new(4, 2)));
    let (base, repo_root) = spawn_with(pool, GitBodyRoom::global()).await;
    (base, pool, repo_root)
}

async fn spawn_with(
    pool: &'static GitSessionLimiter,
    bodies: &'static GitBodyRoom,
) -> (String, std::path::PathBuf) {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let returned_repo_root = repo_root.clone();
    let app = rg_http::create_router_for_test(build_test_app_state_with(
        db,
        repo_root,
        StateOverrides {
            git_sessions: Some(pool),
            git_bodies: Some(bodies),
            ..Default::default()
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        // What was not read of a refused body is dealt with here only.
        rg_http::serve_for_test(listener, app).await;
    });
    wait_for_listener(&addr.to_string()).await;
    (format!("http://{addr}"), returned_repo_root)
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

/// More than is kept in memory of a request, in lines that change nothing.
fn padding(line: &str) -> String {
    pkt(line).repeat(100 * 1024 / line.len())
}

/// A push that makes the branch `name` where `main` is.
fn large_push(bare: &Path, name: &str) -> Vec<u8> {
    let head = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["rev-parse", "main"], Some(bare))
        .unwrap();
    head.ensure_success().unwrap();
    let head = head.stdout_str().trim().to_string();
    let mut push = padding(&format!("shallow {head}\n"));
    let zero = "0".repeat(40);
    push += &pkt(&format!("{zero} {head} refs/heads/{name}\0report-status\n"));
    push += "0000";
    let mut push = push.into_bytes();
    push.extend_from_slice(b"PACK\0\0\0\x02\0\0\0\0");
    let end = gix::ObjectId::from_hex(b"029d08823bd8a8eab510ad6ac75c823cfd3ed31e").unwrap();
    push.extend_from_slice(end.as_slice());
    push
}

fn large_fetch() -> Vec<u8> {
    let agent = padding(&format!("agent={}\n", "a".repeat(1000)));
    format!("{}{agent}00010000", pkt("command=ls-refs\n")).into_bytes()
}

/// Somebody with a public repository that has a commit.
struct Someone {
    url: String,
    token: String,
    bare: std::path::PathBuf,
}

impl Someone {
    async fn new(base: &str, repo_root: &Path, name: &str) -> Self {
        let token = register_user(base, name, &format!("{name}@example.com"), "Qz7$wRtm").await;
        create_repo(base, &token, "public").await;
        let bare = repo_root.join(name).join("public.git");
        two_commits(&bare);
        Self {
            url: format!("{base}/{name}/public"),
            token,
            bare,
        }
    }

    fn request(&self, service: &str, body: impl Into<reqwest::Body>) -> reqwest::RequestBuilder {
        let request = reqwest::Client::new()
            .post(format!("{}/git-{service}-pack", self.url))
            .header(
                "Content-Type",
                format!("application/x-git-{service}-pack-request"),
            )
            .body(body);
        if service == "upload" {
            // Anybody may ask.
            request.header("Git-Protocol", "version=2")
        } else {
            request.bearer_auth(&self.token)
        }
    }

    async fn sends(&self, service: &str, body: Vec<u8>) -> reqwest::Response {
        self.request(service, body).send().await.unwrap()
    }

    /// Send all of `body` but its end, which goes when the sender does.
    fn begins(&self, service: &str, mut body: Vec<u8>) -> Slow {
        let end = body.split_off(body.len() - 4);
        let (go_on, wait) = tokio::sync::oneshot::channel::<()>();
        let parts = futures::stream::once(async { Ok::<_, std::io::Error>(body) });
        let parts = futures::StreamExt::chain(
            parts,
            futures::stream::once(async move {
                wait.await.ok();
                Ok(end)
            }),
        );
        let request = self.request(service, reqwest::Body::wrap_stream(parts));
        Slow {
            answer: tokio::spawn(async move { request.send().await.unwrap() }),
            go_on,
        }
    }
}

struct Slow {
    answer: tokio::task::JoinHandle<reqwest::Response>,
    go_on: tokio::sync::oneshot::Sender<()>,
}

impl Slow {
    async fn ends(self) -> reqwest::Response {
        self.go_on.send(()).ok();
        self.answer.await.unwrap()
    }
}

fn arriving(repo_root: &Path) -> usize {
    let staging = rg_core::staging::StagingArea::GitRequests.path_in(repo_root);
    std::fs::read_dir(staging).map_or(0, |files| files.count())
}

async fn until_arriving(repo_root: &Path, bodies: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while arriving(repo_root) != bodies {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} bodies on the disk, not {bodies}", arriving(repo_root)));
}

/// A room of two bodies, one for each account or address.
fn small_room() -> &'static GitBodyRoom {
    Box::leak(Box::new(GitBodyRoom {
        pushes: GitSessionLimiter::new(2, 1),
        fetches: GitSessionLimiter::new(2, 1),
    }))
}

/// card_b1500925a459: a push was put on the disk whole, however many others were on
/// their way there, and only then asked for a place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_finds_no_room_is_not_put_on_the_disk() {
    let pool: &'static GitSessionLimiter = Box::leak(Box::new(GitSessionLimiter::new(4, 2)));
    let (base, root) = spawn_with(pool, small_room()).await;
    let first = Someone::new(&base, &root, "room_first").await;
    let second = Someone::new(&base, &root, "room_second").await;
    let third = Someone::new(&base, &root, "room_third").await;

    let slow = first.begins("receive", large_push(&first.bare, "slow"));
    until_arriving(&root, 1).await;
    // The share of the account.
    let push = large_push(&first.bare, "more");
    assert_busy(first.sends("receive", push.clone()).await).await;
    // Of a length that is not said it is noticed as it comes.
    assert_busy(first.begins("receive", push.clone()).answer.await.unwrap()).await;
    assert_eq!(arriving(&root), 1);

    // The room of everybody.
    let other = second.begins("receive", large_push(&second.bare, "slow"));
    until_arriving(&root, 2).await;
    assert_busy(
        third
            .sends("receive", large_push(&third.bare, "more"))
            .await,
    )
    .await;
    assert_eq!(arriving(&root), 2);

    // Nobody who waits is in the way of a clone, however much it asks for, or of a
    // push that needs no file.
    assert_eq!(take_free(pool, None).len(), 4);
    for body in [b"0000".to_vec(), large_fetch()] {
        let fetched = third.sends("upload", body).await;
        assert!(fetched.status().is_success(), "{}", fetched.status());
    }
    let mut small = large_push(&third.bare, "small");
    let command = small.windows(5).position(|part| part == b"00000").unwrap();
    small.drain(..command - 4);
    let pushed = third.sends("receive", small).await;
    assert_eq!(
        pushed.text().await.unwrap(),
        "000eunpack ok\n0018ok refs/heads/small\n0000"
    );

    for slow in [slow, other] {
        let pushed = slow.ends().await.text().await.unwrap();
        assert!(pushed.contains("ok refs/heads/slow"), "{pushed}");
    }
    let pushed = first.sends("receive", push).await.text().await.unwrap();
    assert!(pushed.contains("ok refs/heads/more"), "{pushed}");
    until_arriving(&root, 0).await;
}

/// The same for what fetches ask for, which is less but needs no account.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_finds_no_room_is_not_put_on_the_disk() {
    let (base, root) = spawn_with(
        Box::leak(Box::new(GitSessionLimiter::new(4, 2))),
        small_room(),
    )
    .await;
    let owner = Someone::new(&base, &root, "room_fetch").await;
    let slow = owner.begins("upload", large_fetch());
    until_arriving(&root, 1).await;
    assert_busy(owner.sends("upload", large_fetch()).await).await;
    assert_eq!(arriving(&root), 1);
    // An ordinary clone fits in memory, and a push has room of its own.
    assert!(owner
        .sends("upload", b"0000".to_vec())
        .await
        .status()
        .is_success());
    let pushed = owner
        .sends("receive", large_push(&owner.bare, "pushed"))
        .await;
    let pushed = pushed.text().await.unwrap();
    assert!(pushed.contains("ok refs/heads/pushed"), "{pushed}");
    assert!(slow.ends().await.status().is_success());
    let fetched = owner.sends("upload", large_fetch()).await;
    assert!(fetched.status().is_success(), "{}", fetched.status());
}
