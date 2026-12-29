//! Test-only fixtures shared by more than one service module.

use std::fmt::Debug;
use std::future::Future;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use crate::db_retry::{classify_anyhow, Retry};

/// Sink that keeps formatted warning lines so best-effort paths can prove that
/// an operator sees the failure they deliberately do not return to the caller.
#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
    type Writer = CapturedLogs;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

impl CapturedLogs {
    pub(crate) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, guard)
    }

    pub(crate) fn rendered(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log lock")).into_owned()
    }
}

/// A migrated, single-connection SQLite database for tests that break exactly
/// one table. One connection keeps PRAGMA changes and in-memory state aligned.
pub(crate) async fn migrated_memory_database() -> sea_orm::DatabaseConnection {
    let db = rg_db::connect_with_pool("sqlite::memory:", rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect test database");
    rg_db::run_migrations(&db)
        .await
        .expect("run test migrations");
    db
}

/// The repositories `app` and `other` of `alice`, each with a directory that says whose
/// it is, in a database with one connection.
#[cfg(target_os = "linux")]
pub(crate) struct TwoRepositories {
    pub(crate) db: sea_orm::DatabaseConnection,
    pub(crate) root: tempfile::TempDir,
    pub(crate) app: rg_db::entities::repository::Model,
    pub(crate) other: rg_db::entities::repository::Model,
}

#[cfg(target_os = "linux")]
impl TwoRepositories {
    pub(crate) async fn new() -> Self {
        use sea_orm::Set;

        let db = migrated_memory_database().await;
        let user = rg_db::ops::user_ops::create_user(&db, "alice", "alice@example.com", "x", "");
        let user = user.await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let mut rows = Vec::new();
        for name in ["app", "other"] {
            let directory = root.path().join(format!("alice/{name}.git"));
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("whose"), name).unwrap();
            let repo = rg_db::entities::repository::ActiveModel {
                owner_id: Set(user.id),
                name: Set(name.to_string()),
                is_private: Set(true),
                default_branch: Set("main".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            rows.push(rg_db::ops::repo_ops::create(&db, repo).await.unwrap());
        }
        let (other, app) = (rows.pop().unwrap(), rows.pop().unwrap());
        Self {
            db,
            root,
            app,
            other,
        }
    }

    pub(crate) fn at(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(format!("alice/{name}.git"))
    }

    pub(crate) async fn call(&self, repo: &rg_db::entities::repository::Model, name: &str) {
        use sea_orm::ActiveModelTrait as _;

        let mut renamed: rg_db::entities::repository::ActiveModel = repo.clone().into();
        renamed.name = sea_orm::Set(name.to_string());
        renamed.update(&self.db).await.unwrap();
    }

    /// `app` is called `gone`, and `other` has its name.
    pub(crate) async fn swap(&self) {
        std::fs::rename(self.at("app"), self.at("gone")).unwrap();
        self.call(&self.app, "gone").await;
        std::fs::rename(self.at("other"), self.at("app")).unwrap();
        self.call(&self.other, "app").await;
    }

    /// Both have their names again.
    pub(crate) async fn swap_back(&self) {
        std::fs::rename(self.at("app"), self.at("other")).unwrap();
        self.call(&self.other, "other").await;
        std::fs::rename(self.at("gone"), self.at("app")).unwrap();
        self.call(&self.app, "app").await;
    }
}

/// A file of a repository, which whoever opens it has to wait for.
#[cfg(target_os = "linux")]
pub(crate) struct AwaitedFile {
    name: &'static str,
    content: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl AwaitedFile {
    pub(crate) fn head(bare: &std::path::Path) -> Self {
        let content = std::fs::read(bare.join("HEAD")).unwrap();
        std::fs::remove_file(bare.join("HEAD")).unwrap();
        Self::made(bare, "HEAD", content)
    }

    /// The `packed-refs` of a repository that has none. The git that serves a fetch opens
    /// `HEAD` while it still looks for the repository, and this once it is in there.
    pub(crate) fn packed_refs(bare: &std::path::Path) -> Self {
        Self::made(bare, "packed-refs", Vec::new())
    }

    fn made(bare: &std::path::Path, name: &'static str, content: Vec<u8>) -> Self {
        let made = std::process::Command::new("mkfifo")
            .arg(bare.join(name))
            .status();
        assert!(made.expect("run mkfifo").success());
        Self { name, content }
    }

    /// Wait until somebody has opened it at `bare`.
    pub(crate) async fn opened(&self, bare: &std::path::Path) -> tokio::net::unix::pipe::Sender {
        for _ in 0..1000 {
            let pipe = tokio::net::unix::pipe::OpenOptions::new().open_sender(bare.join(self.name));
            if let Ok(pipe) = pipe {
                return pipe;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("nobody opens {}", bare.display());
    }

    /// Give it to the one who waits, and to whoever comes later. It is at `bare` now.
    pub(crate) async fn give(
        self,
        mut pipe: tokio::net::unix::pipe::Sender,
        bare: &std::path::Path,
    ) {
        use tokio::io::AsyncWriteExt as _;

        std::fs::write(bare.join("given"), &self.content).unwrap();
        std::fs::rename(bare.join("given"), bare.join(self.name)).unwrap();
        pipe.write_all(&self.content).await.unwrap();
    }
}

/// Put a migrated SQLite database at `path`, where there is nothing yet.
///
/// The migrations run once per process and the file they leave is copied from
/// then on: a race that is tried a dozen times needs a dozen databases, not a
/// dozen runs of the whole schema history.
pub(crate) async fn write_migrated_database(path: &std::path::Path) {
    static MIGRATED: tokio::sync::OnceCell<Vec<u8>> = tokio::sync::OnceCell::const_new();

    let migrated = MIGRATED
        .get_or_init(|| async {
            let directory = tempfile::tempdir().expect("create a directory for the template");
            let template = directory.path().join("template.db");
            let url = format!("sqlite://{}?mode=rwc", template.display());
            let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
                .await
                .expect("connect to the template database");
            rg_db::run_migrations(&db)
                .await
                .expect("migrate the template database");
            // One whole file, whatever is still in the write-ahead log: closing the
            // pool does not promise that the last connection has written it back.
            let whole = directory.path().join("whole.db");
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                &format!("VACUUM INTO '{}'", whole.display()),
            )
            .await
            .expect("write the template database out");
            std::fs::read(&whole).expect("read the template database")
        })
        .await;
    std::fs::write(path, migrated).expect("write the migrated database");
}

/// A migrated database in a file of `directory`, for work that is dropped while
/// it runs. A query cut short takes its connection along, and a database in
/// memory goes with its only one.
pub(crate) async fn migrated_file_database(
    directory: &std::path::Path,
) -> sea_orm::DatabaseConnection {
    let path = directory.join("test.db");
    write_migrated_database(&path).await;
    let url = format!("sqlite://{}", path.display());
    rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect test database")
}

/// A remote that speaks HTTP Basic: 401 until an `Authorization` header shows
/// up, then 403 so `git` stops instead of retrying. Returns the bound address,
/// number of requests, and the credentials the remote actually received.
///
/// Both outbound-credential paths — mirror sync and repository import — prove
/// the same thing with it: that the secret we stored actually reaches the
/// remote, rather than being kept and then dropped on the floor.
pub(crate) fn spawn_authenticating_remote() -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr").to_string();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let request_counter = Arc::clone(&requests);
    let recorder = Arc::clone(&seen);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            request_counter.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut authorization = None;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(value) = line
                    .strip_prefix("Authorization: ")
                    .or_else(|| line.strip_prefix("authorization: "))
                {
                    authorization = Some(value.trim().to_string());
                }
            }
            let response = match authorization {
                Some(value) => {
                    recorder.lock().expect("lock").push(value);
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
                None => {
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"plombir-git\"\
                     \r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
            };
            if stream.write_all(response.as_bytes()).is_ok() {
                drop(stream.flush());
            }
        }
    });

    (address, requests, seen)
}

/// Two HTTP git sinks on one port: the address admitted by a scripted DNS
/// answer and the address the system resolver returns for `localhost`.
///
/// Loopback aliases stand in for a public first answer and a forbidden rebound
/// answer so the test stays live and deterministic without contacting DNS or a
/// metadata endpoint. A correctly bound git invocation reaches `127.0.0.2`;
/// deleting the `http.curloptResolve` hand-off makes it leave the checked answer
/// and resolve `localhost` independently.
pub(crate) struct RebindingGitRemotes {
    pub(crate) url: String,
    pub(crate) checked_ip: IpAddr,
    pub(crate) checked_requests: Arc<AtomicUsize>,
    pub(crate) rebound_requests: Arc<AtomicUsize>,
}

pub(crate) fn spawn_rebinding_git_remotes() -> RebindingGitRemotes {
    let rebound_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind rebound sink");
    let port = rebound_listener
        .local_addr()
        .expect("rebound address")
        .port();
    let checked_ip = Ipv4Addr::new(127, 0, 0, 2);
    let checked_listener =
        TcpListener::bind((checked_ip, port)).expect("bind checked-answer git sink");
    let checked_requests = Arc::new(AtomicUsize::new(0));
    let rebound_requests = Arc::new(AtomicUsize::new(0));

    spawn_refusing_git_remote(checked_listener, Arc::clone(&checked_requests));
    spawn_refusing_git_remote(rebound_listener, Arc::clone(&rebound_requests));

    RebindingGitRemotes {
        url: format!("http://localhost:{port}/upstream.git"),
        checked_ip: checked_ip.into(),
        checked_requests,
        rebound_requests,
    }
}

/// A checked git endpoint that redirects to a host/port outside its resolve
/// rule, plus the sink that would receive that redirected request.
pub(crate) fn spawn_redirecting_git_remotes() -> RebindingGitRemotes {
    let rebound_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind redirect sink");
    let rebound_port = rebound_listener
        .local_addr()
        .expect("redirect sink address")
        .port();
    let checked_ip = Ipv4Addr::new(127, 0, 0, 2);
    let checked_listener =
        TcpListener::bind((checked_ip, 0)).expect("bind checked redirecting git sink");
    let checked_port = checked_listener
        .local_addr()
        .expect("checked redirect address")
        .port();
    let checked_requests = Arc::new(AtomicUsize::new(0));
    let rebound_requests = Arc::new(AtomicUsize::new(0));
    let checked_counter = Arc::clone(&checked_requests);

    std::thread::spawn(move || {
        for stream in checked_listener.incoming() {
            let Ok(mut stream) = stream else { break };
            checked_counter.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{rebound_port}/metadata\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(response.as_bytes()).is_ok() {
                drop(stream.flush());
            }
        }
    });
    spawn_refusing_git_remote(rebound_listener, Arc::clone(&rebound_requests));

    RebindingGitRemotes {
        url: format!("http://localhost:{checked_port}/upstream.git"),
        checked_ip: checked_ip.into(),
        checked_requests,
        rebound_requests,
    }
}

fn spawn_refusing_git_remote(listener: TcpListener, requests: Arc<AtomicUsize>) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            requests.fetch_add(1, Ordering::SeqCst);
            if stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .is_ok()
            {
                drop(stream.flush());
            }
        }
    });
}

// ── A task parked behind a boundary ──────────────────────────────────────

/// How long a test watches a spawned task before concluding it is still parked
/// behind the boundary under test.
pub(crate) const HELD_TASK_WINDOW: Duration = Duration::from_millis(200);

/// How long a parked writer keeps re-running its whole operation before it
/// reports contention as a failure.
///
/// Far past anything [`HELD_TASK_WINDOW`] plus the surrounding queries can
/// reach, so a loaded machine's scheduling can no longer masquerade as a
/// boundary that let a writer through.
const PARKED_WRITER_DEADLINE: Duration = Duration::from_secs(120);

/// Run one write until the backend stops refusing it for contention.
///
/// The twin of [`rg_db::contention::retry_transaction`] for a *test* writer
/// that a sibling test deliberately parks behind a held lock. Being refused
/// there says nothing about the boundary under test: SQLite refuses a blocked
/// writer either after its `busy_timeout` or — when waiting could deadlock —
/// immediately, and which one a given attempt meets is decided by the machine
/// rather than by the code under test. A production writer already survives
/// both by re-running its transaction; a test writer that does not is testing
/// how busy the machine was.
///
/// `attempt` must be a *whole* operation, because that is the unit being
/// re-run. The deadline is the point of the helper: no observation window can
/// reach it, so an exhausted budget can no longer be read as "the writer got
/// through".
pub(crate) async fn write_while_the_lock_is_held<F, Fut>(mut attempt: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let deadline = Instant::now() + PARKED_WRITER_DEADLINE;
    let mut refusals = 0usize;
    loop {
        match attempt().await {
            Ok(()) => return Ok(()),
            Err(error)
                if classify_anyhow(&error) != Retry::AfterWaiting || Instant::now() >= deadline =>
            {
                return Err(error)
            }
            Err(_) => {
                refusals += 1;
                tokio::time::sleep(rg_db::contention::contention_backoff(refusals)).await;
            }
        }
    }
}

/// Assert a spawned task is still parked behind the boundary under test — and
/// say what it actually did when it is not.
///
/// `assert!(timeout(window, &mut task).await.is_err())` reads `Err` as "still
/// parked". A task that returned an error, and a task that panicked, both
/// resolve the future *immediately* — so `is_err()` is false and the assertion
/// reports the opposite of the truth: "it crossed the boundary" when in fact it
/// never got in, with the real failure left in the task's own output. Keep the
/// outcome in the message instead.
///
/// `crossed` names the boundary the task would have crossed, so the contract
/// still reads as the test's subject.
pub(crate) async fn assert_task_stays_blocked<T>(task: &mut JoinHandle<T>, crossed: &str)
where
    T: Debug,
{
    match tokio::time::timeout(HELD_TASK_WINDOW, task).await {
        Err(_still_parked) => {}
        Ok(Ok(outcome)) => {
            panic!("{crossed} — the task finished with {outcome:?} instead of waiting")
        }
        Ok(Err(panic)) => {
            panic!("{crossed} — the task panicked instead of waiting: {panic}")
        }
    }
}

/// A git remote that accepts pushes: `git http-backend` behind a minimal
/// HTTP/1.1 front, serving every bare repository under `root`.
///
/// HTTP Basic is required — 401 until an `Authorization` header shows up — and
/// every header received is recorded, so a push mirror test can prove both
/// that the push landed and which credential carried it. The remote's user is
/// the login half of that header, which is what lets `http-backend` accept
/// `git-receive-pack` at all.
///
/// It is an LFS server too, the way a forge is: `<repo>.git/info/lfs/objects/batch`
/// answers `upload` with an `upload` and a `verify` action for each object it
/// does not hold and with no action for one it does, and keeps what is
/// uploaded in [`FakeLfs`].
pub(crate) struct GitHttpBackend {
    pub(crate) url: String,
    pub(crate) authorizations: Arc<Mutex<Vec<String>>>,
    pub(crate) lfs: Arc<Mutex<FakeLfs>>,
}

/// The LFS half of a [`GitHttpBackend`].
#[derive(Default)]
pub(crate) struct FakeLfs {
    /// Objects the remote holds, by oid.
    pub(crate) objects: std::collections::HashMap<String, Vec<u8>>,
    /// The oids each `upload` batch asked about, in order.
    pub(crate) upload_batches: Vec<Vec<String>>,
    /// Every `PUT` of an object, by oid.
    pub(crate) uploads: Vec<String>,
    /// Every `verify` of an object, by oid.
    pub(crate) verified: Vec<String>,
}

/// Answer an LFS request of a [`GitHttpBackend`], or `None` for a git one.
fn fake_lfs_response(
    lfs: &Mutex<FakeLfs>,
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> Option<String> {
    let respond = |status: &str, content_type: &str, body: String| {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let mut lfs = lfs.lock().expect("lfs");
    if path.ends_with("/info/lfs/objects/batch") {
        let request: serde_json::Value = serde_json::from_slice(body).expect("batch body");
        assert_eq!(request["operation"], "upload", "the fake serves uploads");
        let objects = request["objects"].as_array().expect("batch objects");
        let oids = objects
            .iter()
            .map(|object| object["oid"].as_str().expect("oid").to_string())
            .collect::<Vec<_>>();
        lfs.upload_batches.push(oids);
        let answer = objects
            .iter()
            .map(|object| {
                let oid = object["oid"].as_str().expect("oid");
                if lfs.objects.contains_key(oid) {
                    serde_json::json!({"oid": oid, "size": object["size"]})
                } else {
                    serde_json::json!({
                        "oid": oid,
                        "size": object["size"],
                        "actions": {
                            "upload": {"href": format!("http://{address}/lfs-objects/{oid}")},
                            "verify": {"href": format!("http://{address}/lfs-verify")},
                        },
                    })
                }
            })
            .collect::<Vec<_>>();
        let answer = serde_json::json!({"transfer": "basic", "objects": answer}).to_string();
        return Some(respond("200 OK", "application/vnd.git-lfs+json", answer));
    }
    if let Some(oid) = path.strip_prefix("/lfs-objects/") {
        assert_eq!(method, "PUT");
        lfs.uploads.push(oid.to_string());
        lfs.objects.insert(oid.to_string(), body.to_vec());
        return Some(respond("200 OK", "text/plain", String::new()));
    }
    if path == "/lfs-verify" {
        let request: serde_json::Value = serde_json::from_slice(body).expect("verify body");
        let oid = request["oid"].as_str().expect("oid").to_string();
        let held = lfs
            .objects
            .get(&oid)
            .is_some_and(|bytes| Some(bytes.len() as u64) == request["size"].as_u64());
        lfs.verified.push(oid);
        return Some(if held {
            respond("200 OK", "application/vnd.git-lfs+json", "{}".to_string())
        } else {
            respond(
                "404 Not Found",
                "application/vnd.git-lfs+json",
                "{}".to_string(),
            )
        });
    }
    None
}

struct HttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

/// One whole request of git's, or nothing when the connection ended first.
fn read_http_request(reader: &mut impl BufRead) -> Option<HttpRequest> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let mut request = HttpRequest {
        method: parts.next().unwrap_or_default().to_string(),
        target: parts.next().unwrap_or_default().to_string(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let header = (name.trim().to_ascii_lowercase(), value.trim().to_string());
            request.headers.push(header);
        }
    }

    let length = request.header("content-length");
    if let Some(length) = length.and_then(|value| value.parse::<usize>().ok()) {
        request.body.resize(length, 0);
        reader.read_exact(&mut request.body).ok()?;
    } else if request
        .header("transfer-encoding")
        .is_some_and(|value| value.contains("chunked"))
    {
        loop {
            let mut size = String::new();
            if reader.read_line(&mut size).unwrap_or(0) == 0 {
                break;
            }
            let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; size + 2];
            if reader.read_exact(&mut chunk).is_err() || size == 0 {
                break;
            }
            request.body.extend_from_slice(&chunk[..size]);
        }
    }
    Some(request)
}

/// What git is given in the tests of transfers: a transfer from
/// [`spawn_unhurried_git_remote`] takes longer than a command may, and never
/// pauses for as long as it may be silent. nextest gives every test a process of
/// its own, and with it these limits.
pub(crate) fn hurry_git() {
    rg_git::cli_gateway::init_global_gateway(rg_git::cli_gateway::GitTimeouts {
        command: Duration::from_secs(3),
        transfer_idle: Duration::from_secs(3),
        ..Default::default()
    })
    .expect("git gateway");
}

/// What git is given in the tests of LFS servers that say nothing: a transfer that
/// moves is over in good time, and the objects get four seconds.
pub(crate) fn hurry_transfers() {
    rg_git::cli_gateway::init_global_gateway(rg_git::cli_gateway::GitTimeouts {
        transfer_total: Duration::from_secs(4),
        ..Default::default()
    })
    .expect("git gateway");
}

/// Files that do not compress, enough for [`spawn_unhurried_git_remote`] to be
/// some seconds about them.
pub(crate) fn write_a_lot(directory: &std::path::Path) {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for file in 0..128 {
        let noise: Vec<u8> = (0..256)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .collect();
        std::fs::write(directory.join(format!("noise-{file}")), noise).expect("write noise");
    }
}

/// A git remote for `repository` that sends 8 KiB at a time, some of them a
/// second. After `silent_after` bytes of an answer it sends nothing more, and
/// keeps the connection. As an LFS server it takes a request and never answers.
pub(crate) fn spawn_unhurried_git_remote(
    repository: &std::path::Path,
    silent_after: Option<usize>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let repository = repository.to_str().expect("UTF-8 path").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let repository = repository.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("remote runtime")
                    .block_on(answer_without_hurry(stream, &repository, silent_after))
                    .ok()
            });
        }
    });
    let url = format!("http://{address}/upstream.git");
    UNHURRIED.lock().expect("remotes").push(url.clone());
    url
}

static UNHURRIED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Whether `url` is of [`spawn_unhurried_git_remote`], or of its LFS server. A
/// mirror may use it, which is the only way to a whole pass here: every address
/// of this machine is refused.
pub(crate) fn is_unhurried_git_remote(url: &str) -> bool {
    UNHURRIED.lock().expect("remotes").iter().any(|remote| {
        url.strip_prefix(remote.as_str())
            .is_some_and(|path| path.is_empty() || path.starts_with('/'))
    })
}

static ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Whether a [`spawn_unhurried_git_remote`] of this test was asked for something
/// with `what` in its path.
pub(crate) fn a_remote_was_asked_for(what: &str) -> bool {
    let asked = ASKED.lock().expect("requests");
    asked.iter().any(|target| target.contains(what))
}

/// What the shutdown of a server waits for before it closes the database.
pub(crate) async fn background_work_is_over() -> bool {
    let tracker = crate::task_tracker::delivery_tracker();
    tracker.close();
    tokio::time::timeout(Duration::from_secs(20), tracker.wait())
        .await
        .is_ok()
}

async fn answer_without_hurry(
    mut stream: std::net::TcpStream,
    repository: &str,
    silent_after: Option<usize>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(request) = read_http_request(&mut reader) else {
        return Ok(());
    };
    ASKED.lock().expect("requests").push(request.target.clone());
    if request.target.contains("/info/lfs/") {
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
    let service = if request.target.contains("git-receive-pack") {
        "receive-pack"
    } else {
        "upload-pack"
    };
    let advertises = request.method == "GET";
    let mut args = vec![service, "--stateless-rpc"];
    let what = if advertises {
        args.push("--advertise-refs");
        "advertisement"
    } else {
        "result"
    };
    args.push(repository);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-{service}-{what}\r\n\
         Connection: close\r\n\r\n"
    )?;
    if advertises {
        let line = format!("# service=git-{service}\n");
        write!(stream, "{:04x}{line}0000", line.len() + 4)?;
    }

    let mut child = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .spawn_async_with_env(&args, None, &[])
        .await
        .expect("spawn the remote's git");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(&request.body).await?;
    drop(stdin);
    let mut stdout = child.stdout.take().expect("stdout");
    let mut sent = 0;
    let mut piece = [0; 8192];
    loop {
        let length = stdout.read(&mut piece).await?;
        if length == 0 {
            break;
        }
        stream.write_all(&piece[..length])?;
        sent += length;
        if advertises {
            continue;
        }
        if silent_after.is_some_and(|limit| sent >= limit) {
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    child.wait().await.map(drop)
}

pub(crate) fn spawn_git_http_backend(root: &std::path::Path) -> GitHttpBackend {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let authorizations: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&authorizations);
    let lfs: Arc<Mutex<FakeLfs>> = Arc::default();
    let lfs_state = Arc::clone(&lfs);
    let root = root.to_path_buf();

    std::thread::spawn(move || {
        // The gateway's streamed spawn is the one that takes stdin, and it is
        // async; one small runtime serves every request this remote answers.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("backend runtime");
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let Some(request) = read_http_request(&mut reader) else {
                continue;
            };
            let header = |name: &str| request.header(name);
            let HttpRequest {
                method,
                target,
                body,
                ..
            } = &request;

            let Some(authorization) = header("authorization") else {
                let response = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic \
                                realm=\"plombir-git\"\r\nContent-Length: 0\r\nConnection: \
                                close\r\n\r\n";
                drop(stream.write_all(response.as_bytes()));
                continue;
            };
            recorder.lock().expect("lock").push(authorization.clone());
            let user = authorization
                .strip_prefix("Basic ")
                .and_then(|encoded| STANDARD.decode(encoded).ok())
                .and_then(|decoded| String::from_utf8(decoded).ok())
                .and_then(|pair| pair.split_once(':').map(|(user, _)| user.to_string()))
                .unwrap_or_default();

            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            if let Some(response) = fake_lfs_response(&lfs_state, address, method, path, body) {
                if stream.write_all(response.as_bytes()).is_ok() {
                    drop(stream.flush());
                }
                continue;
            }
            let content_type = header("content-type").unwrap_or_default();
            let content_length = body.len().to_string();
            let project_root = root.to_string_lossy().into_owned();
            let env = [
                ("GIT_PROJECT_ROOT", project_root.as_str()),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("REQUEST_METHOD", method.as_str()),
                ("PATH_INFO", path),
                ("QUERY_STRING", query),
                ("CONTENT_TYPE", content_type.as_str()),
                ("CONTENT_LENGTH", content_length.as_str()),
                ("REMOTE_USER", user.as_str()),
                ("REMOTE_ADDR", "127.0.0.1"),
            ];
            let output = runtime.block_on(async {
                use tokio::io::AsyncWriteExt;
                let mut child = rg_git::cli_gateway::global_gateway()
                    .as_ref()
                    .expect("git gateway")
                    .spawn_async_with_env(&["http-backend"], None, &env)
                    .await
                    .expect("spawn git http-backend");
                let mut stdin = child.stdin.take().expect("stdin");
                let body = body.clone();
                let writer = tokio::spawn(async move {
                    drop(stdin.write_all(&body).await);
                });
                let output = child.wait_with_output().await.expect("http-backend output");
                drop(writer.await);
                output
            });

            let split = output
                .stdout
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|at| (at, 4))
                .or_else(|| {
                    output
                        .stdout
                        .windows(2)
                        .position(|window| window == b"\n\n")
                        .map(|at| (at, 2))
                });
            let (cgi_headers, cgi_body) = match split {
                Some((at, skip)) => (
                    String::from_utf8_lossy(&output.stdout[..at]).into_owned(),
                    output.stdout[at + skip..].to_vec(),
                ),
                None => (String::new(), output.stdout.clone()),
            };
            let mut status = "200 OK".to_string();
            let mut response_headers = String::new();
            for line in cgi_headers.lines() {
                let line = line.trim_end();
                match line.split_once(':') {
                    Some((name, value)) if name.eq_ignore_ascii_case("status") => {
                        status = value.trim().to_string();
                    }
                    Some((name, _)) if name.eq_ignore_ascii_case("content-length") => {}
                    Some(_) => {
                        response_headers.push_str(line);
                        response_headers.push_str("\r\n");
                    }
                    None => {}
                }
            }
            let head = format!(
                "HTTP/1.1 {status}\r\n{response_headers}Content-Length: {}\r\nConnection: \
                 close\r\n\r\n",
                cgi_body.len()
            );
            if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&cgi_body).is_ok() {
                drop(stream.flush());
            }
        }
    });

    GitHttpBackend {
        url: format!("http://{address}"),
        authorizations,
        lfs,
    }
}

/// The git processes `work` starts on this thread, by their command lines.
pub(crate) fn git_commands_of<T>(work: impl FnOnce() -> T) -> (T, Vec<String>) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
        .with_ansi(false)
        .finish();
    let answer = tracing::subscriber::with_default(subscriber, work);
    let commands = logs
        .rendered()
        .lines()
        .filter(|line| line.contains("git_cli{") && line.trim_end().ends_with(": new"))
        .map(str::to_string)
        .collect();
    (answer, commands)
}

/// Leave `lock` as a thread that panicked while it held it does.
pub(crate) fn poison<T: Send>(lock: &Mutex<T>) {
    std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            let _held = lock.lock();
            panic!("a thread died while it held the lock");
        });
        assert!(holder.join().is_err());
    });
    assert!(lock.is_poisoned());
}

/// A listener on this machine that answers every request as Telegram answers a
/// message it has sent, and how many it has answered.
fn answering() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let answered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&answered);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
            count.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"ok":true,"result":{"message_id":1}}"#;
            let length = body.len();
            let _gone = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
        }
    });
    (address, answered)
}

/// Whether `test`, run again in a process whose environment names a proxy,
/// sends its request past that proxy.
///
/// The environment of this process is everybody's, so it is left alone. In the
/// other one `test` finds the port to send its request to in
/// [`past_the_proxy_to`], where a plain client has first shown that the proxy
/// is taken by whoever does not refuse it.
pub(crate) fn assert_goes_past_a_proxy(test: &str) {
    let (target, reached) = answering();
    let (proxy, proxied) = answering();
    let proxy = format!("http://{proxy}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(PROXY_TARGET, target.port().to_string())
        .env("http_proxy", &proxy)
        .env("https_proxy", &proxy)
        .env("all_proxy", &proxy)
        .env_remove("no_proxy")
        .env_remove("NO_PROXY")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(proxied.load(Ordering::SeqCst), 1, "only the plain client");
    assert_eq!(reached.load(Ordering::SeqCst), 1);
}

const PROXY_TARGET: &str = "PLOMBIR_GIT_TEST_PROXY_TARGET";

/// The port to send the request to, in the process
/// [`assert_goes_past_a_proxy`] began, and nothing in any other.
pub(crate) async fn past_the_proxy_to() -> Option<u16> {
    let port = std::env::var(PROXY_TARGET).ok()?.parse().unwrap();
    crate::platform::tls::install_crypto_provider();
    reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .unwrap();
    Some(port)
}

#[cfg(test)]
mod parked_task_tests {
    use super::*;

    /// The window is what "still parked" means, so a task that outlives it must
    /// be read as parked and nothing else.
    #[tokio::test]
    async fn a_task_that_outlives_the_window_is_read_as_parked() {
        let mut parked = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        assert_task_stays_blocked(&mut parked, "the parked task crossed the boundary").await;
        parked.abort();
    }

    /// The inversion this helper exists for: a task that was *refused* resolves
    /// immediately, and the old `.is_err()` spelling reported that as the task
    /// having crossed the boundary — the opposite of the truth, with the real
    /// failure left in the task's own output.
    #[tokio::test]
    #[should_panic(expected = "the task finished with Err(\"refused\") instead of waiting")]
    async fn a_refused_task_is_not_reported_as_having_crossed() {
        let mut refused = tokio::spawn(async { Err::<(), &str>("refused") });
        assert_task_stays_blocked(&mut refused, "the writer crossed the boundary").await;
    }

    /// A panic drops whatever the task was going to signal through, so it also
    /// resolves the handle immediately. Same inversion, same requirement.
    #[tokio::test]
    #[should_panic(expected = "the task panicked instead of waiting")]
    async fn a_panicking_task_is_not_reported_as_having_crossed() {
        let mut panicking = tokio::spawn(async { panic!("the writer never got in") });
        assert_task_stays_blocked(&mut panicking, "the writer crossed the boundary").await;
    }

    /// Which failures are contention is `rg_db`'s predicate and is tested there
    /// against real backend error codes — a hand-built `sqlx` error here would
    /// only test the fixture. What this helper owes is the other half: anything
    /// that is *not* contention must escape on the first attempt, or a test
    /// writer spins for two minutes on a failure re-running cannot fix.
    #[tokio::test]
    async fn a_failure_that_is_not_contention_escapes_un_retried() {
        let attempts = std::cell::Cell::new(0usize);
        let error = write_while_the_lock_is_held(|| {
            attempts.set(attempts.get() + 1);
            async { Err(anyhow::anyhow!("the row does not exist")) }
        })
        .await
        .expect_err("a failure that is not contention must escape");
        assert_eq!(attempts.get(), 1, "a real failure must not be re-run");
        assert!(format!("{error:#}").contains("the row does not exist"));
    }
}
