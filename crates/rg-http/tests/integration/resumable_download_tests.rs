//! A stored file goes out as it is read, is checked against its digest on the
//! way, and is continued from any byte (card_7f8ab4b604e2): a package, a release
//! asset, a layer of an image, an LFS object, an artifact of a CI job and a file
//! attached to an issue alike (card_f89ce2864929).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_RANGE, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use reqwest::{Method, StatusCode};
use rg_core::blob_storage::{BlobKey, BlobMetadata, BlobStorage, LocalBlobStorage};
use sha2::Digest as _;

use crate::common::{
    build_test_app_state_with, register_full, setup_test_db, upload_artifact_metadata,
    wait_for_listener, StateOverrides,
};

const OWNER: &str = "resumer";
const REPO: &str = "files";
/// More than is held back until the digest is known, several times over.
const SIZE: usize = 700 * 1024 + 13;

/// Storage that has no path to give, as a remote one has none.
struct Pathless(LocalBlobStorage);

type Answer<'a, T> = BoxFuture<'a, rg_core::blob_storage::Result<T>>;

impl BlobStorage for Pathless {
    fn backend_name(&self) -> &'static str {
        "pathless"
    }
    fn put<'a>(&'a self, key: &'a BlobKey, data: &'a [u8]) -> Answer<'a, BlobMetadata> {
        self.0.put(key, data)
    }
    fn put_file<'a>(&'a self, key: &'a BlobKey, source: &'a Path) -> Answer<'a, BlobMetadata> {
        self.0.put_file(key, source)
    }
    fn get<'a>(&'a self, key: &'a BlobKey) -> Answer<'a, Vec<u8>> {
        self.0.get(key)
    }
    fn metadata<'a>(&'a self, key: &'a BlobKey) -> Answer<'a, BlobMetadata> {
        self.0.metadata(key)
    }
    fn exists<'a>(&'a self, key: &'a BlobKey) -> Answer<'a, bool> {
        self.0.exists(key)
    }
    fn delete<'a>(&'a self, key: &'a BlobKey) -> Answer<'a, bool> {
        self.0.delete(key)
    }
    fn list<'a>(&'a self, prefix: Option<&'a BlobKey>) -> Answer<'a, Vec<BlobMetadata>> {
        self.0.list(prefix)
    }
    fn move_prefix<'a>(&'a self, from: &'a BlobKey, to: &'a BlobKey) -> Answer<'a, bool> {
        self.0.move_prefix(from, to)
    }
    fn delete_prefix<'a>(&'a self, prefix: &'a BlobKey) -> Answer<'a, bool> {
        self.0.delete_prefix(prefix)
    }
}

/// `size` bytes that differ from place to place; `seed` tells files apart.
fn content(size: usize, seed: usize) -> Vec<u8> {
    (0..size)
        .map(|at| ((at * 31 + at / 251 + seed) % 256) as u8)
        .collect()
}

fn hex_digest(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

struct Fixture {
    base: String,
    token: String,
    repo_root: PathBuf,
    repo_id: i64,
    db: rg_db::DatabaseConnection,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

/// A stored file and the address it is downloaded from.
struct Stored {
    kind: &'static str,
    url: String,
    content: Vec<u8>,
}

struct Reply {
    status: StatusCode,
    headers: reqwest::header::HeaderMap,
    /// `None` when the transfer broke before its end.
    body: Option<Vec<u8>>,
}

impl Reply {
    fn header(&self, name: reqwest::header::HeaderName) -> Option<&str> {
        self.headers
            .get(name)
            .map(|value| value.to_str().expect("text"))
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::over(|root| Arc::new(LocalBlobStorage::new(root))).await
    }

    /// A server with one private repository, over the storage `storage` makes.
    async fn over(storage: impl FnOnce(&Path) -> Arc<dyn BlobStorage>) -> Self {
        let (db, dir) = setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let state = build_test_app_state_with(
            db.clone(),
            repo_root.clone(),
            StateOverrides {
                blob_storage: Some(storage(&repo_root)),
                ..Default::default()
            },
        );
        let app = rg_http::create_router_for_test(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let _dir = dir;
            axum::serve(listener, app).await.unwrap();
        });
        wait_for_listener(&addr).await;
        let base = format!("http://{addr}");
        let (token, _) = register_full(&base, OWNER, "resumer@example.test").await;
        let client = reqwest::Client::new();
        let created = client
            .post(format!("{base}/api/v1/repos"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "name": REPO, "is_private": true, "auto_init": true, "readme": "default",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 201);
        let created: serde_json::Value = created.json().await.unwrap();
        Self {
            base,
            token,
            repo_root,
            repo_id: created["id"].as_i64().unwrap(),
            db,
            client,
            server,
        }
    }

    fn api(&self, path: &str) -> String {
        format!("{}/api/v1/repos/{OWNER}/{REPO}/{path}", self.base)
    }

    async fn sent(&self, what: &str, request: reqwest::RequestBuilder) -> reqwest::Response {
        let response = request.bearer_auth(&self.token).send().await.unwrap();
        let status = response.status();
        assert!(
            status.is_success(),
            "{what}: {status} {}",
            response.text().await.unwrap()
        );
        response
    }

    async fn package(&self, content: Vec<u8>) -> Stored {
        self.sent(
            "publish a package",
            self.client
                .post(self.api("packages/generic/publish?name=widget&version=1.0.0"))
                .header("content-disposition", "attachment; filename=\"widget.bin\"")
                .body(content.clone()),
        )
        .await;
        Stored {
            kind: "package",
            url: self.api("packages/generic/widget/1.0.0/widget.bin"),
            content,
        }
    }

    async fn asset(&self, content: Vec<u8>) -> Stored {
        let release: serde_json::Value = self
            .sent(
                "create a release",
                self.client.post(self.api("releases")).json(
                    &serde_json::json!({"tag_name": "v1", "title": "One", "body": "", "is_draft": false, "is_prerelease": false}),
                ),
            )
            .await
            .json()
            .await
            .unwrap();
        let asset: serde_json::Value = self
            .sent(
                "upload an asset",
                self.client
                    .post(self.api(&format!("releases/{}/assets", release["id"])))
                    .header("content-disposition", "attachment; filename=image.bin")
                    .body(content.clone()),
            )
            .await
            .json()
            .await
            .unwrap();
        Stored {
            kind: "release asset",
            url: self.api(&format!("releases/assets/{}/download", asset["id"])),
            content,
        }
    }

    async fn layer(&self, content: Vec<u8>) -> Stored {
        let uploads = format!("{}/v2/{OWNER}/{REPO}/blobs/uploads/", self.base);
        let started = self.sent("start a layer", self.client.post(uploads)).await;
        let location = started.headers()["location"].to_str().unwrap().to_string();
        let digest = format!("sha256:{}", hex_digest(&content));
        self.sent(
            "push a layer",
            self.client
                .put(format!("{}{location}", self.base))
                .query(&[("digest", digest.as_str())])
                .body(content.clone()),
        )
        .await;
        Stored {
            kind: "layer",
            url: format!("{}/v2/{OWNER}/{REPO}/blobs/{digest}", self.base),
            content,
        }
    }

    async fn lfs_object(&self, content: Vec<u8>) -> Stored {
        let oid = hex_digest(&content);
        let batch: serde_json::Value = self
            .sent(
                "announce an LFS object",
                self.client
                    .post(self.api("lfs/objects/batch"))
                    .json(&serde_json::json!({
                        "operation": "upload",
                        "objects": [{"oid": oid, "size": content.len()}],
                        "transfers": ["basic"],
                    })),
            )
            .await
            .json()
            .await
            .unwrap();
        let href = batch["objects"][0]["actions"]["upload"]["href"]
            .as_str()
            .expect("an upload address");
        let stored = self
            .client
            .put(href)
            .body(content.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(stored.status(), 200);
        Stored {
            kind: "LFS object",
            url: self.api(&format!("lfs/objects/{oid}")),
            content,
        }
    }

    async fn artifact(&self, content: Vec<u8>) -> Stored {
        use rg_db::ops::{pipeline_ops, runner_ops};

        let db = &self.db;
        let (runner, runner_token) =
            runner_ops::register_runner(db, None, self.repo_id, "builder", "", None, None, None)
                .await
                .unwrap();
        let sha = "1234567890123456789012345678901234567890";
        let pipeline =
            pipeline_ops::create_pipeline(db, self.repo_id, sha, "refs/heads/main", "manual", None)
                .await
                .unwrap();
        let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
            .await
            .unwrap();
        let job = pipeline_ops::create_job(
            db, stage.id, "build", "make", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .unwrap();
        pipeline_ops::assign_job(db, job.id, runner.id)
            .await
            .unwrap();
        assert!(
            rg_db::ops::pipeline_ops::start_job_if_active(db, job.id, None)
                .await
                .unwrap()
        );
        let uploaded = upload_artifact_metadata(
            &self.base,
            &self.client,
            &self.repo_root,
            runner.id,
            job.id,
            &runner_token,
            "image.bin",
            &content,
        )
        .await;
        assert_eq!(uploaded.status(), 201, "upload an artifact");
        let artifact: serde_json::Value = uploaded.json().await.unwrap();
        Stored {
            kind: "artifact",
            url: format!("{}/api/v1/artifacts/{}/download", self.base, artifact["id"]),
            content,
        }
    }

    async fn attachment(&self, content: Vec<u8>) -> Stored {
        let issue: serde_json::Value = self
            .sent(
                "open an issue",
                self.client
                    .post(self.api("issues"))
                    .json(&serde_json::json!({"title": "It breaks", "body": "See the log"})),
            )
            .await
            .json()
            .await
            .unwrap();
        let assets = self.api(&format!("issues/{}/assets", issue["number"]));
        let file = reqwest::multipart::Part::bytes(content.clone())
            .file_name("log.txt")
            .mime_str("text/plain")
            .unwrap();
        let attachment: serde_json::Value = self
            .sent(
                "attach a file",
                self.client
                    .post(&assets)
                    .multipart(reqwest::multipart::Form::new().part("attachment", file)),
            )
            .await
            .json()
            .await
            .unwrap();
        Stored {
            kind: "attachment",
            url: format!("{assets}/{}", attachment["id"]),
            content,
        }
    }

    /// One of each, `size` bytes long.
    async fn one_of_each(&self, size: usize) -> Vec<Stored> {
        vec![
            self.package(content(size, 1)).await,
            self.asset(content(size, 2)).await,
            self.layer(content(size, 3)).await,
            self.lfs_object(content(size, 4)).await,
            self.artifact(content(size, 5)).await,
            self.attachment(content(size, 6)).await,
        ]
    }

    async fn ask(
        &self,
        method: Method,
        stored: &Stored,
        headers: &[(reqwest::header::HeaderName, &str)],
    ) -> Reply {
        let mut request = self
            .client
            .request(method, &stored.url)
            .bearer_auth(&self.token);
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let response = request.send().await.expect("an answer");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.bytes().await.ok().map(|body| body.to_vec());
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn whole(&self, stored: &Stored) -> Reply {
        self.ask(Method::GET, stored, &[]).await
    }

    async fn part(&self, stored: &Stored, range: &str) -> Reply {
        self.ask(Method::GET, stored, &[(RANGE, range)]).await
    }

    /// The file `stored` is kept in, and whether it is packed there.
    fn file_of(&self, stored: &Stored) -> (PathBuf, bool) {
        let mut folders = vec![self.repo_root.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    if bytes == stored.content {
                        return (path, false);
                    }
                    if zstd::decode_all(&bytes[..]).is_ok_and(|plain| plain == stored.content) {
                        return (path, true);
                    }
                }
            }
        }
        panic!("no file holds the {}", stored.kind);
    }

    /// Write `content` over the file `stored` is kept in.
    fn overwrite(&self, stored: &Stored, content: &[u8]) {
        // A change within one tick of the clock of the file system would leave
        // no trace in the times of the file.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (path, packed) = self.file_of(stored);
        let bytes = if packed {
            zstd::encode_all(content, 0).unwrap()
        } else {
            content.to_vec()
        };
        std::fs::write(path, bytes).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The file with its last bit turned: everything before it is as it was.
fn damaged(stored: &Stored) -> Vec<u8> {
    let mut content = stored.content.clone();
    *content.last_mut().unwrap() ^= 1;
    content
}

/// What a client may ask of a file, and what it gets.
async fn assert_can_be_continued(fixture: &Fixture, stored: &Stored) {
    let kind = stored.kind;
    let tail = format!("bytes {}-{}/{SIZE}", SIZE - 1000, SIZE - 1);
    for (range, content_range, expected) in [
        (
            format!("bytes={}-", SIZE - 1000),
            tail.clone(),
            &stored.content[SIZE - 1000..],
        ),
        ("bytes=-1000".into(), tail, &stored.content[SIZE - 1000..]),
        (
            "bytes=100000-300000".into(),
            format!("bytes 100000-300000/{SIZE}"),
            &stored.content[100_000..=300_000],
        ),
        (
            format!("bytes=5-{}", SIZE * 2),
            format!("bytes 5-{}/{SIZE}", SIZE - 1),
            &stored.content[5..],
        ),
        (
            "bytes=0-".into(),
            format!("bytes 0-{}/{SIZE}", SIZE - 1),
            &stored.content[..],
        ),
    ] {
        let reply = fixture.part(stored, &range).await;
        assert_eq!(reply.status, 206, "{kind}, {range}");
        assert_eq!(
            reply.header(CONTENT_RANGE),
            Some(content_range.as_str()),
            "{kind}, {range}"
        );
        assert_eq!(
            reply.header(CONTENT_LENGTH),
            Some(expected.len().to_string().as_str()),
            "{kind}, {range}"
        );
        assert!(
            reply.body.as_deref() == Some(expected),
            "{kind}, {range}: other bytes"
        );
    }

    let past = fixture.part(stored, &format!("bytes={SIZE}-")).await;
    assert_eq!(past.status, 416, "{kind}");
    assert_eq!(
        past.header(CONTENT_RANGE),
        Some(format!("bytes */{SIZE}").as_str()),
        "{kind}"
    );

    // Several parts at once, or something that is no range: the whole.
    for range in ["bytes=0-1,5-6", "bytes=9-5", "bytes=x-", "lines=1-2"] {
        let reply = fixture.part(stored, range).await;
        assert_eq!(reply.status, 200, "{kind}, {range}");
        assert!(
            reply.body.as_deref() == Some(&stored.content[..]),
            "{kind}, {range}"
        );
    }

    // "The rest, if it is still the same."
    let tag = format!("\"{}\"", hex_digest(&stored.content));
    for (if_range, status) in [
        (tag.as_str(), 206),
        ("\"another\"", 200),
        ("Sat, 26 Dec 2026 00:00:00 GMT", 200),
    ] {
        let reply = fixture
            .ask(
                Method::GET,
                stored,
                &[(RANGE, "bytes=1000-"), (IF_RANGE, if_range)],
            )
            .await;
        assert_eq!(reply.status, status, "{kind}, If-Range: {if_range}");
        assert_eq!(reply.header(ETAG), Some(tag.as_str()), "{kind}");
    }
}

#[tokio::test]
async fn a_download_goes_on_where_it_stopped() {
    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(SIZE).await {
        // First of all, before anybody has taken the file whole.
        assert_can_be_continued(&fixture, &stored).await;

        let whole = fixture.whole(&stored).await;
        assert_eq!(whole.status, 200, "{}", stored.kind);
        assert_eq!(whole.header(ACCEPT_RANGES), Some("bytes"));
        assert!(whole.body.as_deref() == Some(&stored.content[..]));
    }
}

/// The file view shows the same object under the name it is committed by, and a
/// part of it is content of this origin no less than the whole.
#[tokio::test]
async fn a_part_of_a_committed_file_cannot_run_as_this_origin_either() {
    let fixture = Fixture::new().await;
    let object = fixture.lfs_object(content(SIZE, 5)).await;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {SIZE}\n",
        hex_digest(&object.content)
    );
    fixture
        .sent(
            "commit a pointer",
            fixture
                .client
                .post(fixture.api("contents/page.html"))
                .json(&serde_json::json!({
                    "branch": "main", "content": pointer, "message": "Add a page",
                })),
        )
        .await;
    let page = Stored {
        kind: "committed file",
        url: fixture.api("raw/page.html"),
        content: object.content,
    };
    for (range, status) in [(None, 200), (Some("bytes=5-9"), 206)] {
        let reply = match range {
            None => fixture.whole(&page).await,
            Some(range) => fixture.part(&page, range).await,
        };
        assert_eq!(reply.status, status);
        for (name, starts_with) in [
            (CONTENT_TYPE, "application/octet-stream"),
            (CONTENT_DISPOSITION, "attachment"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ] {
            let value = reply.header(name.clone()).unwrap_or_default();
            assert!(value.starts_with(starts_with), "{status}, {name}: {value}");
        }
    }
}

/// A backend with no path hands the content over in memory. That is no reason to
/// begin again from the first byte.
#[tokio::test]
async fn storage_without_a_path_is_no_exception() {
    let fixture = Fixture::over(|root| Arc::new(Pathless(LocalBlobStorage::new(root)))).await;
    for stored in fixture.one_of_each(SIZE).await {
        assert_can_be_continued(&fixture, &stored).await;

        fixture.overwrite(&stored, &damaged(&stored));
        for reply in [
            fixture.whole(&stored).await,
            fixture.part(&stored, "bytes=0-9").await,
        ] {
            assert_eq!(reply.status, 500, "{}", stored.kind);
        }
    }
}

/// `HEAD` says what a `GET` would, and is no part of anything.
#[tokio::test]
async fn a_head_request_describes_the_whole_file() {
    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(SIZE).await {
        assert_eq!(fixture.whole(&stored).await.status, 200);
        let head = fixture
            .ask(Method::HEAD, &stored, &[(RANGE, "bytes=5-9")])
            .await;
        assert_eq!(head.status, 200, "{}", stored.kind);
        assert_eq!(
            head.header(CONTENT_LENGTH),
            Some(SIZE.to_string().as_str()),
            "{}",
            stored.kind
        );
        assert_eq!(head.header(ACCEPT_RANGES), Some("bytes"), "{}", stored.kind);
        assert_eq!(
            head.header(ETAG),
            Some(format!("\"{}\"", hex_digest(&stored.content)).as_str()),
            "{}",
            stored.kind
        );
    }

    // The length of a packed object is not known before it was unpacked once.
    // Then nothing is said of it, and least of all that it is empty.
    let unread = fixture.lfs_object(content(SIZE, 9)).await;
    let head = fixture.ask(Method::HEAD, &unread, &[]).await;
    assert_eq!(head.status, 200);
    assert_ne!(head.header(CONTENT_LENGTH), Some("0"));
}

/// The digest is known only at the end, and by then most of the file is gone
/// out. What must not happen is that the client takes it for the file.
#[tokio::test]
async fn a_damaged_file_never_arrives_whole() {
    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(SIZE).await {
        fixture.overwrite(&stored, &damaged(&stored));

        let whole = fixture.whole(&stored).await;
        assert_eq!(
            whole.status, 200,
            "{}: the file was read to its end before the first byte went out",
            stored.kind
        );
        assert!(
            whole.body.is_none(),
            "{}: a damaged file arrived as a complete one",
            stored.kind
        );
        // A part carries no digest that would give it away, so the file is
        // checked before the first byte of one.
        for range in [
            "bytes=0-9".to_string(),
            "bytes=1000-".to_string(),
            format!("bytes={SIZE}-"),
        ] {
            let part = fixture.part(&stored, &range).await;
            assert_eq!(part.status, 500, "{}, {range}", stored.kind);
        }
    }
}

/// That a file was good once says nothing of what stands in its place now.
#[tokio::test]
async fn a_file_damaged_after_it_was_checked_is_checked_again() {
    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(SIZE).await {
        assert!(fixture.whole(&stored).await.body.is_some());
        assert_eq!(fixture.part(&stored, "bytes=0-9").await.status, 206);

        fixture.overwrite(&stored, &damaged(&stored));
        let part = fixture.part(&stored, "bytes=0-9").await;
        assert_eq!(part.status, 500, "{}", stored.kind);
    }
}

/// What fits into the part that is held back is checked before anything is said,
/// so the answer is an error and not a broken transfer. A file cut to nothing is
/// the smallest of these, and has no last piece to hold back.
#[tokio::test]
async fn a_small_damaged_file_is_refused_outright() {
    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(2000).await {
        let good = fixture.whole(&stored).await;
        assert_eq!(good.status, 200, "{}", stored.kind);
        assert_eq!(good.header(CONTENT_LENGTH), Some("2000"), "{}", stored.kind);

        fixture.overwrite(&stored, &damaged(&stored));
        assert_eq!(fixture.whole(&stored).await.status, 500, "{}", stored.kind);
    }

    let fixture = Fixture::new().await;
    for stored in fixture.one_of_each(SIZE).await {
        fixture.overwrite(&stored, b"");
        assert_eq!(
            fixture.whole(&stored).await.status,
            500,
            "{}, cut to nothing",
            stored.kind
        );
        // "Nothing after that" would tell a client that has the first 1000 bytes
        // that it has everything.
        let rest = fixture.part(&stored, "bytes=1000-").await;
        assert_eq!(rest.status, 500, "{}, cut to nothing", stored.kind);
    }
}

/// The server remembers that a file is good, and not who may have it.
#[tokio::test]
async fn a_checked_file_is_still_only_for_those_who_may_read_it() {
    let fixture = Fixture::new().await;
    let (stranger, _) = register_full(&fixture.base, "stranger", "stranger@example.test").await;
    for stored in fixture.one_of_each(SIZE).await {
        assert_eq!(fixture.part(&stored, "bytes=0-9").await.status, 206);
        for token in [None, Some(&stranger)] {
            let mut request = fixture.client.get(&stored.url).header(RANGE, "bytes=0-9");
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let status = request.send().await.unwrap().status();
            assert!(
                matches!(status.as_u16(), 401 | 403 | 404),
                "{}: {status}",
                stored.kind
            );
        }
    }
}
