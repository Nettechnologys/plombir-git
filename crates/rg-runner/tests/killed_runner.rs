//! What a runner killed with `kill -9` leaves behind, and the runner that comes
//! back in its place (card_16c81d80c763).
//!
//! Nothing of a killed process runs, so the processes of its job went on, and so
//! did the container of a job with an `image:`. The next runner asked for work
//! at once and worked beside them.
//!
//! The binary itself is killed here. The server and `docker` are stand-ins: the
//! server hands out one job and looks, whenever it is asked for a job again,
//! at what is still at work; `docker` keeps its one container as a file.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DOCKER: &str = r##"#!/bin/sh
# One container, kept in files. Listings by label answer nothing.
state="$(dirname "$0")/../docker-state"
id=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210
command="$1"
case "$command" in
info)
    case "$*" in *'{{.ID}}'*) echo stand-in-daemon ;; esac ;;
image)
    echo sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ;;
create)
    while [ $# -gt 0 ]; do
        [ "$1" = --name ] && echo "$2" > "$state/name"
        shift
    done
    echo "$id" ;;
start)
    echo $$ > "$state/client"
    : > "$state/running"
    exec sleep 60 ;;
ps)
    [ -f "$state/name" ] || exit 0
    name="$(cat "$state/name")"
    for argument; do
        case "$argument" in name=^*)
            case "$name" in "${argument#name=^}"*) echo "$id" ;; esac ;;
        esac
    done ;;
rm)
    [ -f "$state/name" ] || exit 0
    for argument; do
        if [ "$argument" = "$id" ] || [ "$argument" = "$(cat "$state/name")" ]; then
            rm -f "$state/running" "$state/name"
            exit 0
        fi
    done ;;
esac
exit 0
"##;

/// Writes down its processes and goes on for a minute.
const SCRIPT: &str = r#"sleep 60 &
echo $! > "$ROOT/child"
echo $$ > "$ROOT/shell"
wait"#;

/// Where one test keeps its runners, its job and its Docker.
struct Host {
    root: tempfile::TempDir,
    server: String,
    /// What was at work each time a runner asked for a job, the first time
    /// excepted: that one got the job.
    asked: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Host {
    fn new(image: Option<&str>) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        for directory in ["bin", "tmp", "docker-state"] {
            std::fs::create_dir(root.path().join(directory)).unwrap();
        }
        let docker = root.path().join("bin/docker");
        std::fs::write(&docker, DOCKER).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

        let job = serde_json::json!({
            "job_id": 41,
            "name": "long",
            "script": [SCRIPT],
            "image": image,
            "variables": { "ROOT": root.path() },
            "cache_key": null,
            "cache_paths": null,
            "artifact_name": null,
            "artifact_paths": null,
            "timeout": 600
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(ServerState {
            job: Mutex::new(Some(job.to_string())),
            root: root.path().to_path_buf(),
            asked: asked.clone(),
        });
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = state.clone();
                std::thread::spawn(move || state.answer(stream));
            }
        });
        Self {
            root,
            server,
            asked,
        }
    }

    fn start_runner(&self) -> Runner {
        let root = self.root.path();
        let path = std::env::var("PATH").unwrap();
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(root.join("runner.log"))
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_plombir-git-runner"))
            .args(["run", "--server", &self.server])
            .args(["--runner-id", "7", "--token", "secret", "--config"])
            .arg(root.join("absent.toml"))
            .env_clear()
            .env("PATH", format!("{}:{path}", root.join("bin").display()))
            .env("HOME", root)
            .env("TMPDIR", root.join("tmp"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Runner(child)
    }

    fn wait_until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "{what} did not happen; the runners said:\n{}",
                std::fs::read_to_string(self.root.path().join("runner.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until a runner asks for a job once more: what was at work then.
    fn at_work_when_asked(&self) -> Vec<String> {
        let before = self.asked.lock().unwrap().len();
        self.wait_until("another question for a job", || {
            self.asked.lock().unwrap().len() > before
        });
        self.asked.lock().unwrap()[before].clone()
    }

    /// What the jobs of this host left in the runner's directory.
    fn job_files(&self) -> Vec<PathBuf> {
        let jobs = self.root.path().join("tmp/plombir-git-runner/jobs");
        let mut files: Vec<PathBuf> = std::fs::read_dir(jobs)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    }
}

/// Killed at the latest when the test ends.
struct Runner(Child);

impl Runner {
    /// `kill -9`.
    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

struct ServerState {
    job: Mutex<Option<String>>,
    root: PathBuf,
    asked: Arc<Mutex<Vec<Vec<String>>>>,
}

impl ServerState {
    fn answer(&self, mut stream: TcpStream) {
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |length| length.trim().parse().unwrap());
        let mut body = vec![0; length];
        if stream.read_exact(&mut body).is_err() {
            return;
        }

        let path = head.split_whitespace().nth(1).unwrap_or_default();
        let (status, body) = if path.contains("/jobs/poll") {
            let job = self.job.lock().unwrap().take();
            match job {
                Some(job) => ("200 OK", job.into_bytes()),
                None => {
                    self.asked.lock().unwrap().push(at_work(&self.root));
                    std::thread::sleep(Duration::from_millis(100));
                    ("204 No Content", Vec::new())
                }
            }
        } else if path.ends_with("/workspace") {
            let archive = tar::Builder::new(Vec::new()).into_inner().unwrap();
            ("200 OK", archive)
        } else if path.ends_with("/status") {
            ("200 OK", br#"{"active":true}"#.to_vec())
        } else {
            ("200 OK", b"{}".to_vec())
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        // The runner may have been killed meanwhile.
        drop(stream.write_all(head.as_bytes()));
        drop(stream.write_all(&body));
    }
}

/// The processes and the container of the job that run now.
fn at_work(root: &Path) -> Vec<String> {
    let mut found: Vec<String> = ["shell", "child", "docker-state/client"]
        .into_iter()
        .filter(|name| {
            std::fs::read_to_string(root.join(name)).is_ok_and(|pid| process_is_running(pid.trim()))
        })
        .map(str::to_string)
        .collect();
    if root.join("docker-state/running").exists() {
        found.push("container".to_string());
    }
    found
}

/// A process nobody has waited for yet runs no more.
fn process_is_running(pid: &str) -> bool {
    !pid.is_empty()
        && std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state != "Z" && state != "X")
        })
}

#[test]
fn a_local_job_of_a_killed_runner_is_over_before_the_next_one_asks_for_work() {
    let host = Host::new(None);
    let runner = host.start_runner();
    host.wait_until("the start of the job", || {
        at_work(host.root.path()) == ["shell", "child"]
    });
    runner.kill();
    assert_eq!(
        at_work(host.root.path()),
        ["shell", "child"],
        "the kill took the job with it, so there is nothing to clean up"
    );

    let _next = host.start_runner();
    assert_eq!(
        host.at_work_when_asked(),
        Vec::<String>::new(),
        "the job of the killed runner went on when the next one asked for work"
    );
    assert_eq!(host.job_files(), Vec::<PathBuf>::new());
}

#[test]
fn a_container_of_a_killed_runner_is_gone_before_the_next_one_asks_for_work() {
    let host = Host::new(Some("alpine:3.20"));
    let runner = host.start_runner();
    host.wait_until("the start of the container", || {
        at_work(host.root.path()) == ["docker-state/client", "container"]
    });
    runner.kill();

    let _next = host.start_runner();
    assert_eq!(
        host.at_work_when_asked(),
        Vec::<String>::new(),
        "the container of the killed runner went on when the next one asked for work"
    );
    assert_eq!(host.job_files(), Vec::<PathBuf>::new());
}

/// Two runners of one host may share the directory their jobs are in.
#[test]
fn a_runner_that_starts_leaves_the_job_of_another_one_alone() {
    let host = Host::new(None);
    let _at_work = host.start_runner();
    host.wait_until("the start of the job", || {
        at_work(host.root.path()) == ["shell", "child"]
    });
    let files = host.job_files();

    let _next = host.start_runner();
    assert_eq!(host.at_work_when_asked(), ["shell", "child"]);
    let mut kept = host.job_files();
    kept.retain(|file| files.contains(file));
    assert_eq!(kept, files);
}
