//! The SSH port of a running `plombir-git serve` under a client, or a machine,
//! that does not behave.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::serve_visibility::Server;

/// The first bytes the SSH server says to a new connection.
fn banner(addr: SocketAddr) -> std::io::Result<[u8; 8]> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut said = [0; 8];
    stream.read_exact(&mut said)?;
    Ok(said)
}

/// card_fe9146a4f067: a server out of file descriptors cannot take a
/// connection, and that ended the SSH server until the next restart. It has to
/// say that it is down while it lasts, and to serve again afterwards.
#[cfg(target_os = "linux")]
#[test]
fn ssh_comes_back_once_the_server_has_descriptors_again() {
    /// Let `pid` open no descriptor beyond `soft`; the limit it had.
    fn limit_descriptors(pid: u32, soft: libc::rlim_t) -> libc::rlim_t {
        let pid = libc::pid_t::try_from(pid).expect("a process id");
        let mut was = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both pointers are to `rlimit`s that outlive the calls, and
        // null is how `prlimit` is told that there is no new limit.
        let read = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut was) };
        assert_eq!(read, 0, "{}", std::io::Error::last_os_error());
        let new = libc::rlimit {
            rlim_cur: soft,
            rlim_max: was.rlim_max,
        };
        // SAFETY: as above.
        let set = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &new, std::ptr::null_mut()) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        was.rlim_cur
    }

    /// `/health` over a connection the server already holds.
    fn health(http: &mut TcpStream) -> String {
        write!(http, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").expect("ask /health");
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            http.read_exact(&mut byte)
                .expect("read the head of /health");
            head.push(byte[0]);
        }
        let head = String::from_utf8(head)
            .expect("a UTF-8 head")
            .to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or_else(|| panic!("no length in {head}"));
        let mut said = vec![0; length];
        http.read_exact(&mut said).expect("read /health");
        String::from_utf8(said).expect("a UTF-8 answer")
    }

    let dir = tempfile::tempdir().expect("a directory for the instance");
    let server = Server::start(dir.path(), "127.0.0.1:0", "");
    server.health_with_ssh("ok");
    let ssh = server.ssh_addr();
    assert_eq!(&banner(ssh).expect("SSH answers"), b"SSH-2.0-");
    let mut http = server.connect();
    health(&mut http);

    let limit = limit_descriptors(server.pid(), 0);
    let waiting = TcpStream::connect(ssh).expect("the kernel takes the connection");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let said = health(&mut http);
        if said.contains("\"ssh\":\"down\"") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "SSH takes no connection and /health does not say so: {said}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    limit_descriptors(server.pid(), limit);

    server.health_with_ssh("ok");
    assert_eq!(&banner(ssh).expect("SSH answers again"), b"SSH-2.0-");
    drop(waiting);
}

/// An SSH packet as it travels before the keys are exchanged.
fn plain_packet(payload: &[u8]) -> Vec<u8> {
    let padding = 4 + (8 - (4 + 1 + payload.len() + 4) % 8) % 8;
    let length = u32::try_from(1 + payload.len() + padding).expect("a short packet");
    let mut packet = length.to_be_bytes().to_vec();
    packet.push(u8::try_from(padding).expect("a short padding"));
    packet.extend_from_slice(payload);
    packet.resize(packet.len() + padding, 0);
    packet
}

/// A key exchange offer whose ten algorithm lists all read `algorithm`.
fn key_exchange_offer(algorithm: &str) -> Vec<u8> {
    const KEXINIT: u8 = 20;
    let mut payload = vec![KEXINIT];
    payload.extend_from_slice(&[7; 16]);
    for _ in 0..10 {
        let length = u32::try_from(algorithm.len()).expect("a short name");
        payload.extend_from_slice(&length.to_be_bytes());
        payload.extend_from_slice(algorithm.as_bytes());
    }
    payload.extend_from_slice(&[0; 5]);
    payload
}

/// card_bb8b4fad6bd1: port scanners wrote 189 thousand ERROR lines into the log
/// of one instance in 26 days, by hanging up, offering algorithms nobody has
/// used for years, and sending nonsense. That is the internet, not an error of
/// the server.
#[test]
fn a_port_scanner_leaves_no_error_in_the_log() {
    let dir = tempfile::tempdir().expect("a directory for the instance");
    let server = Server::start(dir.path(), "127.0.0.1:0", "");
    let addr = server.ssh_addr();

    let mut truncated = key_exchange_offer("");
    truncated.truncate(17);
    truncated.extend_from_slice(&[0xff; 4]);
    let scanners = [
        ("hangs up", Vec::new()),
        (
            "offers what the server does not have",
            plain_packet(&key_exchange_offer("rot13")),
        ),
        ("announces 4 GiB of names", plain_packet(&truncated)),
    ];
    let mut ended = 0;
    for (what, packet) in scanners {
        let mut stream = TcpStream::connect(addr).expect("connect to the SSH port");
        stream
            .write_all(b"SSH-2.0-scanner\r\n")
            .and_then(|()| stream.write_all(&packet))
            .expect("speak to the SSH server");
        // The end of what this one sends; the server answers by closing.
        stream
            .shutdown(std::net::Shutdown::Write)
            .expect("finish sending");
        ended += 1;
        let deadline = Instant::now() + Duration::from_secs(30);
        let seen = |log: &str| {
            log.lines()
                .filter(|line| {
                    line.contains("Session error") || line.contains("SSH connection ended early")
                })
                .count()
        };
        while seen(&server.log()) < ended {
            assert!(
                Instant::now() < deadline,
                "the server did not log the end of a scanner that {what}:\n{}",
                server.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let log = server.log();
    let errors: Vec<&str> = log.lines().filter(|line| line.contains("ERROR")).collect();
    assert!(errors.is_empty(), "scanners read as errors: {errors:#?}");
}

/// Passwords tried for names nobody has are the other half of that noise; a
/// password refused to somebody who exists is worth a warning.
#[test]
fn a_password_for_nobody_is_not_a_warning() {
    let dir = tempfile::tempdir().expect("a directory for the instance");
    let server = Server::start(dir.path(), "127.0.0.1:0", "");
    let addr = server.ssh_addr();
    let askpass = dir.path().join("askpass");
    std::fs::write(&askpass, "#!/bin/sh\necho guess\n").expect("write the askpass helper");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&askpass, std::fs::Permissions::from_mode(0o700))
            .expect("make it executable");
    }
    let guess = std::process::Command::new("ssh")
        .args(["-F", "/dev/null", "-p", &addr.port().to_string()])
        .args(["-o", "StrictHostKeyChecking=no"])
        .args(["-o", "UserKnownHostsFile=/dev/null"])
        .args(["-o", "PreferredAuthentications=password"])
        .args(["-o", "NumberOfPasswordPrompts=1"])
        .args(["admin@127.0.0.1", "true"])
        .env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("ssh must be installed for SSH integration tests");
    assert!(!guess.status.success(), "nobody is called admin here");

    let deadline = Instant::now() + Duration::from_secs(30);
    let line = loop {
        let log = server.log();
        if let Some(line) = log
            .lines()
            .find(|line| line.contains("SSH password auth rejected"))
        {
            break line.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "no line about the refused password:\n{log}\nssh said: {}",
            String::from_utf8_lossy(&guess.stderr)
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(line.contains("DEBUG"), "{line}");
}
