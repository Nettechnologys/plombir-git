//! card_9303121925b7: LFS objects, packages, the files of releases and attachments were
//! put on the disk however many others were on their way there.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use reqwest::{header, Method, RequestBuilder, StatusCode};
use rg_core::staging::StagingArea;
use rg_http::upload_room::{UploadRoom, UploadRooms};
use sha2::{Digest as _, Sha256};

use crate::common::{
    build_test_app_state_with, create_initialised_repo, create_issue, register_user,
    setup_test_db_with_connections, wait_for_listener, StateOverrides,
};

const LARGE: usize = 200 * 1024;
const REPO: &str = "uploads";
const BOUNDARY: &str = "plombir-git-boundary";

struct Server {
    base: String,
    root: PathBuf,
    state: rg_http::AppState,
}

/// A server with room for `all` uploads of each kind, `of_one` account, for which one
/// waits so long. It has one connection to its database.
async fn server(all: usize, of_one: usize, waits: Duration) -> Server {
    let room = || UploadRoom::new(all, of_one, waits);
    let rooms = Box::leak(Box::new(UploadRooms {
        lfs: room(),
        packages: room(),
        attachments: room(),
    }));
    let (db, dir) = setup_test_db_with_connections(1).await;
    let root = dir.path().join("repos");
    std::fs::create_dir_all(&root).unwrap();
    let overrides = StateOverrides {
        upload_rooms: Some(rooms),
        ..Default::default()
    };
    let state = build_test_app_state_with(db, root.clone(), overrides);
    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _dir = dir;
        rg_http::serve_for_test(listener, app).await;
    });
    wait_for_listener(&address).await;
    Server {
        base: format!("http://{address}"),
        root,
        state,
    }
}

impl Server {
    fn arriving(&self) -> usize {
        [
            StagingArea::LfsObjects,
            StagingArea::PackageUploads,
            StagingArea::ReleaseUploads,
            StagingArea::Attachments,
        ]
        .map(|area| std::fs::read_dir(area.path_in(&self.root)).map_or(0, Iterator::count))
        .iter()
        .sum()
    }

    async fn until(&self, what: &str, is_so: impl Fn(&Self) -> bool) {
        let began = Instant::now();
        while !is_so(self) {
            assert!(began.elapsed() < Duration::from_secs(10), "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn someone(&self, name: &str) -> Someone {
        let mail = format!("{name}@example.com");
        let token = register_user(&self.base, name, &mail, "Qz7$wRtm").await;
        create_initialised_repo(&self.base, &token, REPO).await;
        let (_, issue) = create_issue(&self.base, &token, name, REPO, "with files").await;
        let api = format!("{}/api/v1/repos/{name}/{REPO}", self.base);
        let release: serde_json::Value = reqwest::Client::new()
            .post(format!("{api}/releases"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"tag_name": "v1", "title": "v1", "is_draft": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let release = release["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("{release}"));
        Someone {
            api,
            token,
            issue,
            release,
        }
    }
}

struct Someone {
    api: String,
    token: String,
    issue: i64,
    release: i64,
}

fn form(field: &str, file: &[u8]) -> Vec<u8> {
    let head = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{field}\"; \
         filename=\"a.txt\"\r\n\r\n"
    );
    let end = format!("\r\n--{BOUNDARY}--\r\n");
    [head.as_bytes(), file, end.as_bytes()].concat()
}

fn some_bytes(seed: u8) -> Vec<u8> {
    (0..LARGE).map(|i| (i % 251) as u8 ^ seed).collect()
}

impl Someone {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: impl Into<reqwest::Body>,
    ) -> RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .body(body)
    }

    fn lfs(&self, object: &[u8], body: impl Into<reqwest::Body>) -> RequestBuilder {
        let oid = hex::encode(Sha256::digest(object));
        self.request(Method::PUT, &format!("/lfs/objects/{oid}"), body)
    }

    fn package(&self, version: &str, body: impl Into<reqwest::Body>) -> RequestBuilder {
        let path = format!("/packages/generic/publish?name=sample&version={version}");
        self.request(Method::POST, &path, body).header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"a.bin\"",
        )
    }

    /// An upload to each address that takes one, with the kind of its place.
    fn of_every_kind(&self) -> Vec<(&'static str, String, RequestBuilder)> {
        let file = some_bytes(0);
        let form_type = format!("multipart/form-data; boundary={BOUNDARY}");
        let mut all = vec![("lfs", "lfs".to_string(), self.lfs(&file, file.clone()))];
        let release = format!("/releases/{}/assets?name=a.bin", self.release);
        for (method, path) in [
            (
                Method::POST,
                "/packages/generic/publish?name=a&version=1.0.0",
            ),
            (Method::POST, "/packages/npm/publish"),
            (Method::PUT, "/packages/npm/a"),
            (Method::PUT, "/packages/npm/a/-rev/1"),
            (Method::PUT, "/packages/cargo/api/v1/crates/new"),
            (Method::PUT, "/packages/maven/org/a/1.0/a-1.0.jar"),
            (Method::PUT, "/packages/maven/org/a/maven-metadata.xml"),
            (Method::POST, "/packages/rubygems/api/v1/gems"),
            (Method::PUT, "/packages/nuget/publish"),
            (Method::POST, release.as_str()),
        ] {
            let request = self.request(method, path, file.clone());
            let request = request.header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"a.bin\"",
            );
            all.push(("packages", path.to_string(), request));
        }
        for (method, path, field) in [
            (Method::POST, "/packages/pypi/legacy/", "content"),
            (Method::PUT, "/packages/nuget/publish", "package"),
        ] {
            let request = self.request(method, path, form(field, &file));
            let request = request.header(header::CONTENT_TYPE, &form_type);
            all.push(("packages", format!("a form to {path}"), request));
        }
        let path = format!("/issues/{}/assets", self.issue);
        let request = self.request(Method::POST, &path, form("attachment", &file));
        let request = request.header(header::CONTENT_TYPE, &form_type);
        all.push(("attachments", path, request));
        all
    }
}

/// Send all of an upload but its end, which goes with `finish`.
struct Slow {
    answer: tokio::task::JoinHandle<reqwest::Result<reqwest::Response>>,
    finish: tokio::sync::oneshot::Sender<()>,
}

impl Slow {
    fn begin(
        mut file: Vec<u8>,
        first: usize,
        upload: impl FnOnce(reqwest::Body) -> RequestBuilder,
    ) -> Self {
        let end = file.split_off(first);
        let (finish, wait) = tokio::sync::oneshot::channel::<()>();
        let parts = futures::stream::once(async { Ok::<_, std::io::Error>(file) });
        let rest = futures::stream::once(async move {
            wait.await.ok();
            Ok(end)
        });
        let body = reqwest::Body::wrap_stream(futures::StreamExt::chain(parts, rest));
        Self {
            answer: tokio::spawn(upload(body).send()),
            finish,
        }
    }

    async fn ends(self) -> StatusCode {
        self.finish.send(()).ok();
        let answer = self.answer.await.unwrap().unwrap();
        let status = answer.status();
        println!("{status}: {}", answer.text().await.unwrap());
        status
    }
}

async fn refusal(request: RequestBuilder, what: &str) -> String {
    let answer = request.send().await.unwrap();
    // git-lfs heeds `Retry-After` with a 429 only.
    let (status, after) = match what {
        "lfs" => (StatusCode::TOO_MANY_REQUESTS, "10"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "5"),
    };
    assert_eq!(answer.status(), status, "{what}");
    assert_eq!(answer.headers()[header::RETRY_AFTER], after, "{what}");
    answer.text().await.unwrap()
}

/// Whichever way something is uploaded, it needs a place before there is a file of it, and
/// no other kind of upload takes that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_that_finds_no_place_is_not_put_on_the_disk() {
    let server = server(2, 1, Duration::ZERO).await;
    let one = server.someone("room_one").await;
    let other = server.someone("room_other").await;
    let third = server.someone("room_third").await;

    let file = some_bytes(1);
    let form_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let begin = |who: &Someone, kind: &str| match kind {
        "lfs" => Slow::begin(file.clone(), LARGE / 2, |body| who.lfs(&file, body)),
        "packages" => Slow::begin(file.clone(), LARGE / 2, |body| who.package("1.0.0", body)),
        _ => Slow::begin(form("attachment", &file), LARGE / 2, |body| {
            who.request(Method::POST, &format!("/issues/{}/assets", who.issue), body)
                .header(header::CONTENT_TYPE, &form_type)
        }),
    };
    for kind in ["lfs", "packages", "attachments"] {
        let first = begin(&one, kind);
        server
            .until("the first arrives", |it| it.arriving() == 1)
            .await;
        for (of_kind, at, request) in one.of_every_kind() {
            if of_kind == kind {
                println!("{at}");
                let said = refusal(request, kind).await;
                assert!(said.contains("one account"), "{at}: {said}");
                assert_eq!(server.arriving(), 1, "{at}");
            }
        }
        let second = begin(&other, kind);
        server
            .until("the second arrives", |it| it.arriving() == 2)
            .await;
        for (of_kind, at, request) in third.of_every_kind() {
            if of_kind == kind {
                let said = refusal(request, kind).await;
                assert!(said.contains("as it can"), "{at}: {said}");
                assert_eq!(server.arriving(), 2, "{at}");
            }
        }
        // Nor are the others in the way of what is small.
        let small = third.package(kind, "small").send().await.unwrap();
        assert_eq!(small.status(), StatusCode::CREATED);

        // One ends, and one is given up. Either way its place is free again.
        assert!(first.ends().await.is_success(), "{kind}");
        second.answer.abort();
        server.until("both are gone", |it| it.arriving() == 0).await;
        for who in [&one, &other] {
            let again = begin(who, kind);
            server
                .until("there is a place", |it| it.arriving() == 1)
                .await;
            again.ends().await;
            server.until("it is gone", |it| it.arriving() == 0).await;
        }
    }
}

/// `git lfs push` sends eight at once, and so may each of several jobs of one account.
/// They wait for each other rather than fail, without a connection to the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_of_one_account_wait_for_each_other() {
    let server = server(4, 2, Duration::from_secs(20)).await;
    let one = server.someone("room_waits").await;
    let slow: Vec<_> = (0..2)
        .map(|i| {
            let file = some_bytes(i);
            Slow::begin(file.clone(), LARGE / 2, |body| one.lfs(&file, body))
        })
        .collect();
    server
        .until("both places are taken", |it| it.arriving() == 2)
        .await;

    let objects: Vec<_> = (10..34).map(some_bytes).collect();
    let uploads = objects
        .iter()
        .map(|it| tokio::spawn(one.lfs(it, it.clone()).send()));
    let uploads: Vec<_> = uploads.collect();
    let waiting = |it: &Server| it.state.delivery_tracker.len() == 26;
    server.until("all of them wait", waiting).await;
    assert_eq!(server.arriving(), 2);
    // The server has one connection to its database, and answers still.
    let began = Instant::now();
    let repo = one.request(Method::GET, "", "").send().await.unwrap();
    assert!(repo.status().is_success() && began.elapsed() < Duration::from_secs(5));

    for slow in slow {
        assert_eq!(slow.ends().await, StatusCode::OK);
    }
    for upload in uploads {
        assert_eq!(upload.await.unwrap().unwrap().status(), StatusCode::OK);
    }
}

/// Nobody waits for a place who is not there to use it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_ends_with_the_client_and_with_the_server() {
    let server = server(1, 1, Duration::from_secs(3600)).await;
    let one = server.someone("room_gone").await;
    let file = some_bytes(1);
    let slow = Slow::begin(file.clone(), LARGE / 2, |body| one.lfs(&file, body));
    server
        .until("the place is taken", |it| it.arriving() == 1)
        .await;

    let begin = |version: &str| Slow::begin(some_bytes(2), 1000, |body| one.package(version, body));
    let holds = one.package(
        "0.9.0",
        reqwest::Body::wrap_stream(futures::stream::pending::<std::io::Result<Vec<u8>>>()),
    );
    let holds = tokio::spawn(holds.send());
    server
        .until("so is that of packages", |it| it.arriving() == 2)
        .await;

    let leaves = begin("1.0.0");
    server
        .until("it waits", |it| it.state.delivery_tracker.len() == 3)
        .await;
    leaves.answer.abort();
    server
        .until("it is given up", |it| it.state.delivery_tracker.len() == 2)
        .await;

    let stays = begin("1.0.1");
    server
        .until("it waits", |it| it.state.delivery_tracker.len() == 3)
        .await;
    server.state.stopping.cancel();
    let told = stays.answer.await.unwrap().unwrap();
    assert_eq!(told.status(), StatusCode::SERVICE_UNAVAILABLE);
    let said = told.text().await.unwrap();
    assert!(said.contains("restarted"), "{said}");
    holds.abort();
    assert!(slow.ends().await.is_success());
}

/// The file of an upload is there until the package is, and so is its place: here the
/// repository is busy when all of the file has arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_place_is_kept_until_the_package_is_published() {
    use rg_core::operation_lock::{take, Subject};

    let server = server(2, 1, Duration::ZERO).await;
    let one = server.someone("room_kept").await;
    let repo = one.request(Method::GET, "", "").send().await.unwrap();
    let repo: serde_json::Value = repo.json().await.unwrap();
    let subject = Subject::Repository(repo["id"].as_i64().unwrap());
    let busy = take(&server.root, subject).await.unwrap();

    let first = tokio::spawn(one.package("1.0.0", some_bytes(1)).send());
    let all_of_it = |it: &Server| {
        let files = std::fs::read_dir(StagingArea::PackageUploads.path_in(&it.root));
        let mut files = files.into_iter().flatten().flatten();
        files.any(|file| file.metadata().is_ok_and(|it| it.len() == LARGE as u64))
    };
    server.until("all of it is there", all_of_it).await;
    for i in 0..10 {
        refusal(one.package(&format!("1.1.{i}"), some_bytes(2)), "packages").await;
        assert_eq!(server.arriving(), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    drop(busy);
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::CREATED);
    let next = one.package("1.2.0", some_bytes(3)).send().await.unwrap();
    assert_eq!(next.status(), StatusCode::CREATED);
}

/// Whoever asks first whether to send is not asked for anything while there is no place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_asks_first_sends_nothing_without_a_place() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let server = server(1, 1, Duration::from_secs(2)).await;
    let someone = server.someone("asks_first").await;
    let (address, path) = (
        server.base.trim_start_matches("http://"),
        someone.api.trim_start_matches(&server.base),
    );
    let ask = |version: &str| {
        format!(
            "POST {path}/packages/generic/publish?name=sample&version={version} HTTP/1.1\r\n\
             Host: {address}\r\nAuthorization: Bearer {}\r\n\
             Content-Disposition: attachment; filename=\"a.bin\"\r\n\
             Content-Length: {LARGE}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
            someone.token
        )
    };
    let slow = Slow::begin(some_bytes(1), LARGE / 2, |body| {
        someone.package("1.0.0", body)
    });
    server
        .until("the first one is on the disk", |it| it.arriving() == 1)
        .await;

    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_all(ask("2.0.0").as_bytes()).await.unwrap();
    let mut said = [0; 12];
    client.read_exact(&mut said).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&said), "HTTP/1.1 503");

    // With a place it is.
    assert!(slow.ends().await.is_success());
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_all(ask("3.0.0").as_bytes()).await.unwrap();
    client.read_exact(&mut said).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&said), "HTTP/1.1 100");
    client.write_all(&some_bytes(3)).await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.contains("HTTP/1.1 201"), "{answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_upload_and_what_is_no_form_do_not_wait() {
    const SMALL: usize = 64 * 1024;
    let server = server(1, 1, Duration::from_secs(30)).await;
    let someone = server.someone("does_not_wait").await;
    let slow = Slow::begin(some_bytes(1), LARGE / 2, |body| {
        someone.package("1.0.0", body)
    });
    server
        .until("the first one is on the disk", |it| it.arriving() == 1)
        .await;
    let began = Instant::now();

    // Exactly as much as needs no place, by a client that does not say how much it is.
    let small = futures::stream::iter([Ok::<_, std::io::Error>(vec![2; SMALL])]);
    let small = someone.package("2.0.0", reqwest::Body::wrap_stream(small));
    assert!(small.send().await.unwrap().status().is_success());
    let no_form = someone.request(Method::POST, "/packages/pypi/legacy/", some_bytes(3));
    let refused = no_form.send().await.unwrap().status();
    assert!(refused.is_client_error(), "{refused}");
    assert!(
        began.elapsed() < Duration::from_secs(15),
        "one of them waited"
    );
    assert!(slow.ends().await.is_success());
}
