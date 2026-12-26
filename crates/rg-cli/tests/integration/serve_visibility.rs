//! What a running `plombir-git serve` says of the parts nobody looks at until
//! they are needed: its SSH server and its last backup (card_4d25245b6d34).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LAST_BACKUP: &str = "plombir_git_db_backup_last_success_timestamp_seconds";
const SSH_UP: &str = "plombir_git_ssh_up";

/// A server on a port of its own, stopped with the test.
pub(crate) struct Server {
    process: Child,
    http_port: u16,
    log: Arc<Mutex<String>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.process.kill().is_ok() && self.process.wait().is_err() {
            eprintln!("the server under test could not be waited for");
        }
    }
}

impl Server {
    /// Start one with its files in `dir`, and wait until it answers over HTTP.
    pub(crate) fn start(dir: &Path, ssh_addr: &str, config: &str) -> Self {
        let path = |name: &str| dir.join(name).to_str().expect("a UTF-8 path").to_string();
        let config_path = path("plombir-git.toml");
        std::fs::write(
            &config_path,
            format!("[server]\nshutdown_grace_secs = 1\n{config}"),
        )
        .expect("write the config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600))
                .expect("make the config owner-only");
        }
        let mut process = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
            .args(["serve", "--http-addr", "127.0.0.1:0"])
            .args(["--ssh-addr", ssh_addr])
            .args(["--repo-root", &path("repos")])
            .args(["--host-key", &path("host_ed25519")])
            .args([
                "--db-url",
                &format!("sqlite://{}?mode=rwc", path("plombir-git.db")),
            ])
            .args([
                "--jwt-secret",
                "test-jwt-secret-long-enough-for-startup-validation",
            ])
            .args([
                "--encryption-key",
                "test-at-rest-key-independent-from-the-jwt-secret",
            ])
            .args(["--config", &config_path])
            .env("RUST_LOG", "info,rg_ssh=debug")
            .env_remove("PLOMBIR_GIT_METRICS_TOKEN")
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start plombir-git serve");

        let (said, hear) = mpsc::channel();
        let log = Arc::new(Mutex::new(String::new()));
        let written = Arc::clone(&log);
        let stdout = process.stdout.take().expect("stdout is piped");
        std::thread::spawn(move || {
            let mut listening = Some(said);
            // Read to the end: a full pipe would stop the server.
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let mut log = written.lock().expect("the log of the server");
                log.push_str(&line);
                log.push('\n');
                drop(log);
                if !line.contains("HTTP server listening") {
                    continue;
                }
                let port = line
                    .split_once("127.0.0.1:")
                    .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
                    .and_then(|digits: String| digits.parse::<u16>().ok());
                if let (Some(port), Some(said)) = (port, listening.take()) {
                    if said.send(port).is_err() {
                        eprintln!("the test stopped waiting for the server");
                    }
                }
            }
        });
        let mut server = Self {
            process,
            http_port: 0,
            log,
        };
        server.http_port = hear
            .recv_timeout(Duration::from_secs(120))
            .expect("the server listens on HTTP");
        server
    }

    /// The process id, for a test that takes something away from the server.
    pub(crate) fn pid(&self) -> u32 {
        self.process.id()
    }

    /// The lines the server has logged so far, colours included.
    pub(crate) fn log(&self) -> String {
        self.log.lock().expect("the log of the server").clone()
    }

    /// The address its SSH server logged that it listens on.
    pub(crate) fn ssh_addr(&self) -> std::net::SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = self.log();
            let port = log
                .lines()
                .find(|line| line.contains("Starting SSH server"))
                .and_then(|line| line.split_once("127.0.0.1:"))
                .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
                .and_then(|digits: String| digits.parse::<u16>().ok());
            if let Some(port) = port {
                return ([127, 0, 0, 1], port).into();
            }
            assert!(
                Instant::now() < deadline,
                "the SSH server logged no address:\n{log}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A connection that stays open between requests, so that asking needs no
    /// new socket of the server.
    pub(crate) fn connect(&self) -> TcpStream {
        let stream =
            TcpStream::connect(("127.0.0.1", self.http_port)).expect("connect to the server");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("set a read timeout");
        stream
    }

    /// `GET path`: the status and the body.
    fn get(&self, path: &str) -> (u16, String) {
        let mut stream = self.connect();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read the response");
        let (head, body) = response.split_once("\r\n\r\n").expect("an HTTP response");
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .expect("an HTTP status");
        (status, body.to_string())
    }

    /// `/health` once it reports the SSH server as `state`.
    pub(crate) fn health_with_ssh(&self, state: &str) -> (u16, String) {
        let wanted = format!("\"ssh\":\"{state}\"");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (status, body) = self.get("/health");
            if body.contains(&wanted) {
                return (status, body);
            }
            assert!(
                Instant::now() < deadline,
                "/health never said that SSH is {state}: {body}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The value of a metric without labels, if the server exposes it.
    fn metric(&self, name: &str) -> Option<i64> {
        let (status, body) = self.get("/metrics");
        assert_eq!(status, 200, "{body}");
        body.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .map(|value| value.trim().parse().expect("a whole number"))
    }
}

#[test]
fn a_busy_ssh_port_is_reported_and_leaves_http_in_service() {
    let dir = tempfile::tempdir().expect("a directory for the instance");
    let occupied = TcpListener::bind("127.0.0.1:0").expect("occupy an SSH port");
    let ssh_addr = occupied.local_addr().expect("the occupied address");
    let server = Server::start(dir.path(), &ssh_addr.to_string(), "");

    let (status, health) = server.health_with_ssh("down");
    assert_eq!(status, 200, "HTTP serves without SSH: {health}");
    assert!(
        !health.contains(&ssh_addr.port().to_string()) && !health.contains("in use"),
        "/health is public and tells why SSH is down: {health}"
    );
    let (status, ready) = server.get("/readyz");
    assert_eq!(status, 200, "a busy SSH port took HTTP away: {ready}");
    assert_eq!(server.metric(SSH_UP), Some(0));
}

#[test]
fn a_server_with_ssh_and_without_scheduled_backups_says_so() {
    let dir = tempfile::tempdir().expect("a directory for the instance");
    let server = Server::start(dir.path(), "127.0.0.1:0", "");

    server.health_with_ssh("ok");
    assert_eq!(server.metric(SSH_UP), Some(1));
    assert_eq!(
        server.metric(LAST_BACKUP),
        None,
        "without a schedule there is no last backup to alert on"
    );
}

#[test]
fn a_restarted_server_knows_its_last_backup() {
    let dir = tempfile::tempdir().expect("a directory for the instance");
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).expect("create the backup directory");
    let written = SystemTime::now() - Duration::from_secs(3_600);
    std::fs::File::create(
        backups.join("plombir-git-20261226T010203-0d9b1c2e-5a64-4f0e-9b3a-2f6f0c1d7e55.db"),
    )
    .and_then(|snapshot| snapshot.set_modified(written))
    .expect("leave a snapshot of the previous run");
    let server = Server::start(
        dir.path(),
        "127.0.0.1:0",
        &format!("\n[backup]\nenabled = true\ndir = {backups:?}\n"),
    );

    let written = written
        .duration_since(UNIX_EPOCH)
        .expect("a time after 1970")
        .as_secs();
    assert_eq!(
        server.metric(LAST_BACKUP),
        i64::try_from(written).ok(),
        "the snapshot on disk is an hour old"
    );
}
