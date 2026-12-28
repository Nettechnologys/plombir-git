//! card_2ef646d5da5c: what the file edits of many clients take together.
//!
//! The body of an edit is in memory whole. These hold many of them open at once, all
//! but their last byte sent, and look at the resident set of this process: nextest
//! runs every test in one of its own, and the client here has one copy for all.

use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::common::{
    build_test_app_state, create_repo, register_full, setup_test_db, spawn_test_app_with_db,
    spawn_test_app_with_routes_and_db, wait_for_listener,
};
use crate::unread_body_tests::a_job_and_another_runner;

const MIB: usize = 1024 * 1024;
/// How many edits begin at the same time.
const EDITS: usize = 40;
/// How many of them one account has room for: 32 MiB of bodies.
const FIT: usize = 6;

fn resident_bytes() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("read the process status");
    let line = status.lines().find(|line| line.starts_with("VmRSS:"));
    let kib = line.expect("VmRSS").split_whitespace().nth(1).unwrap();
    kib.parse::<usize>().unwrap() * 1024
}

fn edit(size: usize) -> String {
    serde_json::json!({ "content": "a".repeat(size), "message": "edit" }).to_string()
}

/// An edit of `path` that has begun: its head is sent, and nothing of the body.
async fn begin(base: &str, token: &str, repo: &str, path: &str, length: usize) -> TcpStream {
    let authority = base.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(authority).await.unwrap();
    let head = format!(
        "POST /api/v1/repos/{repo}/contents/{path} HTTP/1.1\r\nHost: {authority}\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
         Content-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket
}

async fn answer(socket: &mut TcpStream) -> String {
    let mut answer = Vec::new();
    socket.read_to_end(&mut answer).await.unwrap();
    String::from_utf8(answer).unwrap()
}

async fn post(base: &str, token: &str, path: &str, body: String) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/api/v1/repos/{path}"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .expect("an answer, also to an edit that was not read")
}

#[cfg_attr(
    not(target_os = "linux"),
    ignore = "reads VmRSS from /proc/self/status"
)]
#[tokio::test(flavor = "multi_thread")]
async fn large_edits_take_a_bounded_amount_of_memory_and_small_ones_go_through() {
    // On the listener of the product: a client that sends all of an edit before it looks
    // hears why it was refused only where the server receives the rest of it.
    let (db, dir) = setup_test_db().await;
    let app = rg_http::create_router_for_test(build_test_app_state(db, dir.path().join("repos")));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(rg_http::serve_for_test(listener, app));
    wait_for_listener(&address).await;
    let base = format!("http://{address}");
    let (token, _) = register_full(&base, "editor", "editor@example.com").await;
    let (other, _) = register_full(&base, "other", "other@example.com").await;
    create_repo(&base, &token, "files").await;
    create_repo(&base, &other, "files").await;
    let first = post(&base, &token, "editor/files/contents/first", edit(10)).await;
    assert_eq!(first.status(), 200);

    let large = edit(5 * MIB);
    let (most, last) = large.as_bytes().split_at(large.len() - 1);
    let before = resident_bytes();
    let mut open = Vec::new();
    for n in 0..EDITS {
        let path = format!("large-{n}");
        open.push(begin(&base, &token, "editor/files", &path, large.len()).await);
    }
    // Refused before any of the body is read; the others wait for it.
    let give_up = Instant::now() + Duration::from_secs(5);
    let mut refused = Vec::new();
    while refused.len() < EDITS - FIT && Instant::now() < give_up {
        let mut waiting = Vec::new();
        for mut socket in open {
            let mut byte = [0];
            let ready = tokio::time::timeout(Duration::from_millis(5), socket.peek(&mut byte));
            match ready.await {
                Ok(_) => refused.push(answer(&mut socket).await),
                Err(_) => waiting.push(socket),
            }
        }
        open = waiting;
    }
    for socket in &mut open {
        socket.write_all(most).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let grown = resident_bytes().saturating_sub(before) / MIB;
    println!("{} edits are held in {grown} MiB", open.len());
    assert!(grown < 70, "{} edits take {grown} MiB", open.len());
    assert_eq!(open.len(), FIT);
    for answer in refused {
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(
            answer.to_lowercase().contains("\r\nretry-after: 5\r\n"),
            "{answer}"
        );
        assert!(answer.contains("SERVER_BUSY"), "{answer}");
    }

    // A client that sends all of it without looking hears the same.
    for _ in 0..20 {
        let busy = post(&base, &token, "editor/files/contents/busy", large.clone()).await;
        assert_eq!(busy.status(), 503);
    }
    // Ordinary files are saved meanwhile, and another account has room of its own.
    let small = post(&base, &token, "editor/files/contents/small", edit(20_000)).await;
    assert_eq!(small.status(), 200);
    let theirs = post(&base, &other, "other/files/contents/large", large.clone()).await;
    assert_eq!(theirs.status(), 200);

    // One that is let in is committed, and leaves its room to the next.
    let mut held = open.pop().unwrap();
    held.write_all(last).await.unwrap();
    let saved = answer(&mut held).await;
    assert!(saved.starts_with("HTTP/1.1 200 "), "{saved}");
    let next = post(&base, &token, "editor/files/contents/next", large.clone()).await;
    assert_eq!(next.status(), 200);

    // So does one whose client goes away.
    let give_up = Instant::now() + Duration::from_secs(20);
    drop(open);
    let mut all = Vec::new();
    while all.len() < FIT {
        assert!(Instant::now() < give_up, "{} of {FIT} have room", all.len());
        let socket = begin(&base, &token, "editor/files", "again", large.len()).await;
        let mut byte = [0];
        match tokio::time::timeout(Duration::from_millis(200), socket.peek(&mut byte)).await {
            Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(_) => all.push(socket),
        }
    }
}

/// The manifest of an image is read once its sender may push it.
#[tokio::test(flavor = "multi_thread")]
async fn a_manifest_is_not_waited_for_when_nobody_may_push_it() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "editor", "editor@example.com").await;
    create_repo(&base, &token, "files").await;
    let authority = base.strip_prefix("http://").unwrap();
    let put = |who: String, length: usize| async move {
        let mut socket = TcpStream::connect(authority).await.unwrap();
        let head = format!(
            "PUT /v2/editor/files/manifests/latest HTTP/1.1\r\nHost: {authority}\r\n{who}\
             Content-Type: application/vnd.oci.image.manifest.v1+json\r\n\
             Content-Length: {length}\r\nConnection: close\r\n\r\n"
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket
    };
    let unread = Duration::from_secs(5);

    let mut anonymous = put(String::new(), 4 * MIB).await;
    let refused = tokio::time::timeout(unread, answer(&mut anonymous)).await;
    let refused = refused.expect("the body was waited for");
    assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
    assert!(refused.contains("UNAUTHORIZED"), "{refused}");

    // Who may push has room for 8 of the largest, and hears so in the words of the
    // registry when there is none.
    let bearer = || format!("Authorization: Bearer {token}\r\n");
    let mut open = Vec::new();
    let busy = loop {
        assert!(open.len() <= 8, "there is room for more");
        let mut one = put(bearer(), 4 * MIB).await;
        let soon = Duration::from_millis(500);
        match tokio::time::timeout(soon, answer(&mut one)).await {
            Ok(busy) => break busy,
            Err(_) => open.push(one),
        }
    };
    assert_eq!(open.len(), 8, "{busy}");
    assert!(busy.starts_with("HTTP/1.1 503 "), "{busy}");
    assert!(
        busy.to_lowercase().contains("\r\nretry-after: 5\r\n"),
        "{busy}"
    );
    assert!(busy.contains("\"errors\""), "{busy}");

    // An ordinary one is read meanwhile, and answered for what it says, once the
    // repository has images at all: the first upload is what makes it so.
    let upload = reqwest::Client::new()
        .post(format!("{base}/v2/editor/files/blobs/uploads/"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 202);
    let mut small = put(bearer(), 2).await;
    small.write_all(b"{}").await.unwrap();
    let small = answer(&mut small).await;
    assert!(small.contains("MANIFEST_INVALID"), "{small}");
}

/// The head of a request to `path` that will have a body of `length`.
async fn begin_at(
    base: &str,
    token: &str,
    path: &str,
    content_type: &str,
    length: usize,
) -> TcpStream {
    let authority = base.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(authority).await.unwrap();
    let head = format!(
        "POST /api/v1{path} HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: {content_type}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket
}

/// The messages of agents have the room that edits have.
#[tokio::test(flavor = "multi_thread")]
async fn large_messages_of_an_agent_are_bounded_and_small_ones_are_not() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "agent", "agent@example.com").await;
    let begin = |length| begin_at(&base, &token, "/mcp", "application/json", length);
    let mut open = Vec::new();
    let busy = loop {
        assert!(open.len() <= 8, "there is room for more");
        let mut one = begin(4 * MIB).await;
        match tokio::time::timeout(Duration::from_millis(500), answer(&mut one)).await {
            Ok(busy) => break busy,
            Err(_) => open.push(one),
        }
    };
    assert_eq!(open.len(), 8, "{busy}");
    assert!(busy.starts_with("HTTP/1.1 503 "), "{busy}");
    assert!(busy.contains("SERVER_BUSY"), "{busy}");

    let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let mut small = begin(ping.len()).await;
    small.write_all(ping).await.unwrap();
    let small = answer(&mut small).await;
    assert!(small.starts_with("HTTP/1.1 200 "), "{small}");
}

/// What a runner has to say exists nowhere else, so it waits for room, and the edits
/// of accounts leave it its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_waits_for_its_turn_and_is_kept_whole() {
    let (base, _facts, db) = spawn_test_app_with_routes_and_db().await;
    let (job, [(runner, token), _]) = a_job_and_another_runner(&base, &db).await;
    let path = format!("/runners/{runner}/jobs/{job}/log");
    let begin = |length| begin_at(&base, &token, &path, "text/plain", length);
    let mut open = Vec::new();
    for _ in 0..4 {
        open.push(begin(8 * MIB).await);
    }
    // They have their room once the server has seen all their heads.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let log = format!("{}\nthe last line\n", "a line of a log\n".repeat(20_000));
    let mut late = begin(log.len()).await;
    late.write_all(log.as_bytes()).await.unwrap();
    let mut byte = [0];
    let waits = tokio::time::timeout(Duration::from_secs(2), late.peek(&mut byte)).await;
    assert!(waits.is_err(), "it was not to be answered yet");

    drop(open);
    let taken = answer(&mut late).await;
    assert!(taken.starts_with("HTTP/1.1 200 "), "{taken}");
    let kept = rg_db::ops::pipeline_ops::get_job_log_slice(&db, job, 0, 1_000_000)
        .await
        .unwrap()
        .unwrap()
        .content
        .unwrap_or_default();
    assert!(kept.contains(&log), "{} bytes are kept", kept.len());
}
