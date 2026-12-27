//! How long the server keeps an HTTP connection nobody is using, how many it
//! keeps, and how long a client can hold up its stop (card_d147e98ec61f).

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Longer than any deadline the tests configure, on a loaded machine too.
const PATIENCE: Duration = Duration::from_secs(20);

/// Enough for what a test only prepares with: the start of the server, or an
/// upload that a debug build hashes. No deadline is measured by it.
const PREPARATION: Duration = Duration::from_secs(120);

struct Server {
    process: Child,
    port: u16,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _killed = self.process.kill();
        let _reaped = self.process.wait();
    }
}

/// Start a server with these lines in its `[server]` and `[timeouts]` tables
/// and wait until it answers.
fn serve(server_table: &str, timeouts_table: &str) -> Server {
    let dir = tempfile::tempdir().expect("temporary instance directory");
    let path = |name: &str| {
        dir.path()
            .join(name)
            .to_str()
            .expect("UTF-8 path")
            .to_owned()
    };
    std::fs::write(
        path("plombir-git.toml"),
        format!("[server]\n{server_table}\n[timeouts]\n{timeouts_table}\n"),
    )
    .expect("write the test config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            path("plombir-git.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("make the test config owner-only");
    }
    let log = std::fs::File::create(path("server.log")).expect("create the log");
    let mut process = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
        .args(["serve", "--http-addr", "127.0.0.1:0"])
        .args(["--ssh-addr", "127.0.0.1:0"])
        .args(["--listen-address-file", &path("addresses")])
        .args(["--repo-root", &path("repos")])
        .args(["--host-key", &path("host_ed25519")])
        .args([
            "--db-url",
            &format!("sqlite://{}?mode=rwc", path("plombir-git.db")),
        ])
        .args(["--jwt-secret", "test-jwt-secret-long-enough-for-startup"])
        .args([
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
        ])
        .args(["--config", &path("plombir-git.toml")])
        .current_dir(dir.path())
        .stdout(log.try_clone().expect("share the log"))
        .stderr(log)
        .stdin(Stdio::null())
        .spawn()
        .expect("start plombir-git serve");

    let deadline = Instant::now() + PREPARATION;
    let port = loop {
        if let Some(port) = published_port(Path::new(&path("addresses"))) {
            break port;
        }
        let exited = process.try_wait().expect("ask after the server");
        assert!(
            exited.is_none() && Instant::now() < deadline,
            "the server did not start:\n{}",
            std::fs::read_to_string(path("server.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let server = Server { process, port, dir };
    while !get(&server, "/readyz").starts_with(b"HTTP/1.1 200") {
        assert!(Instant::now() < deadline, "the server is never ready");
        std::thread::sleep(Duration::from_millis(100));
    }
    // The connection of that answer is closed by both ends by now.
    std::thread::sleep(Duration::from_millis(200));
    server
}

fn published_port(addresses: &Path) -> Option<u16> {
    std::fs::read_to_string(addresses)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("http="))?
        .rsplit(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

fn connect(server: &Server) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    stream
        .set_read_timeout(Some(PATIENCE))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(PATIENCE))
        .expect("write timeout");
    stream
}

/// Everything the server says until it closes the connection.
fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut said = Vec::new();
    match stream.read_to_end(&mut said) {
        Ok(_) => said,
        // It closed with bytes of ours unread.
        Err(error) if error.kind() == ErrorKind::ConnectionReset => said,
        Err(error) => panic!(
            "the connection is still open after {:?}: {error}; it said {:?}",
            stream.read_timeout(),
            String::from_utf8_lossy(&said)
        ),
    }
}

fn get(server: &Server, path: &str) -> Vec<u8> {
    let mut stream = connect(server);
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("send the request");
    read_to_end(&mut stream)
}

/// The head of a sign-in whose body is `length` bytes long.
fn sign_in_head(length: usize) -> String {
    format!(
        "POST /api/v1/users/login HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n"
    )
}

const SHORT: &str = "http_header_secs = 2\nhttp_idle_secs = 2";

#[test]
fn a_connection_that_says_nothing_or_half_a_request_is_closed() {
    let server = serve("", SHORT);

    let mut silent = connect(&server);
    let mut half_a_head = connect(&server);
    half_a_head
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nX-Rest: ")
        .unwrap();
    let mut half_a_body = connect(&server);
    half_a_body
        .write_all(format!("{}{{\"login\":", sign_in_head(1000)).as_bytes())
        .unwrap();

    assert!(read_to_end(&mut silent).is_empty());
    let answer = read_to_end(&mut half_a_head);
    assert!(!answer.starts_with(b"HTTP/1.1 200"));
    let answer = read_to_end(&mut half_a_body);
    assert!(!answer.starts_with(b"HTTP/1.1 2"));
}

/// Connect with a receive buffer that takes little of an answer and does not
/// grow.
fn connect_with_little_room(server: &Server) -> TcpStream {
    let connected = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .expect("a runtime to connect in")
        .block_on(async {
            let socket = tokio::net::TcpSocket::new_v4()?;
            socket.set_recv_buffer_size(16 * 1024)?;
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], server.port));
            socket.connect(address).await?.into_std()
        });
    let stream = connected.expect("connect");
    stream.set_nonblocking(false).expect("a blocking socket");
    stream
        .set_read_timeout(Some(PATIENCE))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(PATIENCE))
        .expect("write timeout");
    stream
}

/// Requests, one after another on one connection, whose answers are together
/// more than the buffers between the two hold, and how long those answers are.
/// The document is for whoever is signed in; anyone else gets a line.
fn requests_for_more_than_fits(server: &Server, signed_in: &str) -> (String, usize) {
    let once = send(server, "GET /api-docs/openapi.json", signed_in, b"").len();
    let times = 24 * 1024 * 1024 / once + 1;
    assert!(times < 200, "the document is only {once} bytes long");
    let request = |connection| {
        format!(
            "GET /api-docs/openapi.json HTTP/1.1\r\nHost: localhost\r\n\
             Connection: {connection}\r\n{signed_in}\r\n"
        )
    };
    let requests = request("keep-alive").repeat(times - 1) + &request("close");
    // Each answer but the last lacks its `Connection: close`.
    (requests, (once - 100) * times)
}

#[test]
fn a_client_that_stops_reading_its_answers_is_cut_off() {
    let server = serve("", SHORT);
    let signed_in = found_a_repository(&server);
    let (requests, _) = requests_for_more_than_fits(&server, &signed_in);
    let mut stream = connect_with_little_room(&server);
    stream.write_all(requests.as_bytes()).unwrap();
    let mut start = [0; 1024];
    stream.read_exact(&mut start).unwrap();
    assert!(start.starts_with(b"HTTP/1.1 200"));

    // The server is sending, and from here on nothing is read. What is written
    // now and then finds out whether it still has the connection.
    let stopped = Instant::now();
    let refused = loop {
        if let Err(error) = stream.write_all(b"G") {
            break error;
        }
        assert!(
            stopped.elapsed() < PATIENCE,
            "the server still holds the connection"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        matches!(
            refused.kind(),
            ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
        ),
        "{refused}"
    );
}

#[test]
fn a_client_that_is_only_slow_gets_its_answer() {
    let server = serve("", SHORT);

    // The body takes three times as long as the server waits for a part of it.
    let body = br#"{"login":"nobody","password":"no"}"#;
    let mut stream = connect(&server);
    stream
        .write_all(sign_in_head(body.len()).as_bytes())
        .unwrap();
    for part in body.chunks(3) {
        std::thread::sleep(Duration::from_millis(500));
        stream.write_all(part).unwrap();
    }
    let answer = read_to_end(&mut stream);
    assert!(
        answer.starts_with(b"HTTP/1.1 401"),
        "{:?}",
        String::from_utf8_lossy(&answer)
    );

    // More than the buffers hold, read a little at a time.
    let signed_in = found_a_repository(&server);
    let (requests, answers) = requests_for_more_than_fits(&server, &signed_in);
    let mut stream = connect(&server);
    stream.write_all(requests.as_bytes()).unwrap();
    let started = Instant::now();
    let mut received = 0;
    let mut part = vec![0; 256 * 1024];
    loop {
        match stream.read(&mut part).expect("the answer goes on") {
            0 => break,
            length => received += length,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(started.elapsed() > Duration::from_secs(2));
    assert!(received > answers, "{received} bytes of {answers}");
}

/// Send a whole request and return the whole answer, which has to be a success.
fn send(server: &Server, method_and_path: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut stream = connect(server);
    for set in [TcpStream::set_read_timeout, TcpStream::set_write_timeout] {
        set(&stream, Some(PREPARATION)).expect("time to prepare");
    }
    write!(
        stream,
        "{method_and_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\
         Content-Length: {}\r\n\r\n",
        body.len()
    )
    .expect("send the head");
    stream.write_all(body).expect("send the body");
    let answer = read_to_end(&mut stream);
    assert!(
        answer.starts_with(b"HTTP/1.1 2"),
        "{method_and_path}: {:?}",
        String::from_utf8_lossy(&answer)
    );
    answer
}

/// Make `founder/hello`, the first repository of the server's first account, and
/// return the header that signs it in: neither the API nor git takes a password.
fn found_a_repository(server: &Server) -> String {
    let token = std::fs::read_to_string(server.dir.path().join("setup_token"))
        .expect("read the setup token");
    let answer = send(
        server,
        "POST /api/v1/users/register",
        "Content-Type: application/json\r\n",
        format!(
            r#"{{"username":"founder","email":"founder@example.com","password":"Zq8$trialPass","setup_token":"{}"}}"#,
            token.trim()
        )
        .as_bytes(),
    );
    let answer = String::from_utf8(answer).expect("a text answer");
    let (_, body) = answer
        .split_once("\r\n\r\n")
        .expect("an answer with a body");
    let account: serde_json::Value = serde_json::from_str(body).expect("a JSON answer");
    let signed_in = format!(
        "Authorization: Bearer {}\r\n",
        account["token"].as_str().expect("a token")
    );
    send(
        server,
        "POST /api/v1/repos",
        &format!("Content-Type: application/json\r\n{signed_in}"),
        br#"{"name":"hello"}"#,
    );
    signed_in
}

/// `git_idle_secs` is the bound of a push, also where it is the longer one.
#[test]
fn a_push_that_goes_quiet_has_the_time_git_idle_secs_gives_it() {
    let server = serve("", "http_idle_secs = 2\ngit_idle_secs = 6");
    let signed_in = found_a_repository(&server);

    let mut push = connect(&server);
    write!(
        push,
        "POST /git/founder/hello/git-receive-pack HTTP/1.1\r\nHost: localhost\r\n\
         Connection: close\r\n{signed_in}\
         Content-Type: application/x-git-receive-pack-request\r\n\
         Content-Length: 1000\r\n\r\n0000"
    )
    .unwrap();
    let asked = Instant::now();
    let answer = read_to_end(&mut push);
    assert!(
        answer.starts_with(b"HTTP/1.1 504"),
        "after {:?}: {:?}",
        asked.elapsed(),
        String::from_utf8_lossy(&answer)
    );
    assert!(asked.elapsed() > Duration::from_secs(5));
}

/// ... and of nothing that is not git's.
#[test]
fn a_download_has_the_time_http_idle_secs_gives_it() {
    let server = serve("", "http_idle_secs = 600\ngit_idle_secs = 1");
    let signed_in = found_a_repository(&server);
    let file = "/api/v1/repos/founder/hello/packages/generic";
    // More than the buffers between the two hold.
    let size = 32 * 1024 * 1024;
    send(
        &server,
        &format!("POST {file}/publish?name=widget&version=1.0.0"),
        &format!("Content-Disposition: attachment; filename=\"widget.bin\"\r\n{signed_in}"),
        &vec![b'p'; size],
    );

    let mut download = connect(&server);
    write!(
        download,
        "GET {file}/widget/1.0.0/widget.bin HTTP/1.1\r\nHost: localhost\r\n\
         Connection: close\r\n{signed_in}\r\n"
    )
    .unwrap();
    let mut start = [0; 1024];
    download.read_exact(&mut start).unwrap();
    assert!(start.starts_with(b"HTTP/1.1 200"));
    std::thread::sleep(Duration::from_secs(4));
    let rest = read_to_end(&mut download);
    assert!(
        rest.len() > size - start.len(),
        "the download broke off after {} bytes of {size}",
        rest.len()
    );
}

#[test]
fn a_connection_over_the_ceiling_waits_for_a_free_place() {
    let server = serve("max_http_connections = 2", SHORT);
    let _silent = [connect(&server), connect(&server)];
    std::thread::sleep(Duration::from_millis(200));

    let asked = Instant::now();
    assert!(get(&server, "/readyz").starts_with(b"HTTP/1.1 200"));
    assert!(
        asked.elapsed() > Duration::from_secs(1),
        "a third connection was served beside the two"
    );
}

/// Ask the server to stop the way a supervisor does, and wait until it has.
#[cfg(unix)]
fn stop(server: &mut Server) -> ExitStatus {
    let asked = Instant::now();
    let signalled = Command::new("kill")
        .args(["-TERM", &server.process.id().to_string()])
        .status()
        .expect("run kill");
    assert!(signalled.success());
    loop {
        if let Some(status) = server.process.try_wait().expect("ask after the server") {
            break status;
        }
        assert!(asked.elapsed() < PATIENCE, "the server is still running");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// card_4daf63cdfe5d: git may wait for a source for minutes, and take hours in
/// all. The signal ends the import, before the server closes the database and
/// not by its own end.
#[cfg(unix)]
#[test]
fn a_running_import_is_ended_by_the_signal_to_stop() {
    let source = std::net::TcpListener::bind("127.0.0.1:0").expect("a source");
    let origin = format!("http://{}", source.local_addr().expect("its address"));
    let mut server = serve(
        &format!("[imports]\ntrusted_origins = [\"{origin}\"]"),
        "http_idle_secs = 600",
    );
    let signed_in = found_a_repository(&server);
    send(
        &server,
        "POST /api/v1/imports",
        &format!("Content-Type: application/json\r\n{signed_in}"),
        format!(r#"{{"platform":"git","source_url":"{origin}/a/b.git","target_owner":"founder"}}"#)
            .as_bytes(),
    );
    // It is connected to, and never answers.
    let _asked = source.accept().expect("the import asks the source");

    let status = stop(&mut server);
    let log = std::fs::read_to_string(server.dir.path().join("server.log")).expect("the log");
    assert!(status.success(), "{status}\n{log}");
    assert!(log.contains("import worker canceled"), "{log}");
}

#[cfg(unix)]
#[test]
fn a_hung_client_holds_up_the_stop_for_the_grace_window_only() {
    let mut server = serve(
        "shutdown_grace_secs = 2",
        "http_header_secs = 600\nhttp_idle_secs = 600",
    );
    let mut hung = connect(&server);
    hung.write_all(sign_in_head(1000).as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    let asked = Instant::now();
    let status = stop(&mut server);
    assert!(status.success(), "{status}");
    // The window, the five seconds for what the requests left, and some slack.
    assert!(asked.elapsed() < Duration::from_secs(10));
}

/// Docker kills a container ten seconds after it asked it to stop unless the
/// compose file says otherwise, and the server takes longer by default.
#[test]
fn the_compose_examples_give_the_server_the_time_it_takes_to_stop() {
    let seconds = |file: &str, key: &str| -> u64 {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(file);
        let text = std::fs::read_to_string(&path).expect("read the example");
        text.lines()
            .map(|line| line.trim_start_matches(['#', ' ']))
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_else(|| panic!("{file} does not set {key}"))
            .trim_matches([' ', '=', ':', 's'])
            .parse()
            .unwrap_or_else(|error| panic!("{file}, {key}: {error}"))
    };
    let grace = seconds("plombir-git.example.toml", "shutdown_grace_secs");
    for file in [
        "deploy/docker-compose.yml",
        "deploy/docker-compose.hostdir.yml",
        "deploy/docker-compose.release.yml",
    ] {
        assert!(seconds(file, "stop_grace_period") > grace + 5, "{file}");
    }
}
