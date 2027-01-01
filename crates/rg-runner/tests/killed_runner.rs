//! What a runner killed with `kill -9` leaves behind, and the runner that comes
//! back in its place (card_16c81d80c763). And what a runner says of a job while
//! Docker does not remove its container (W11B-N1).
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DOCKER: &str = r##"#!/bin/sh
# One container, kept in files. Listings by label answer nothing. While there is a
# file `stuck` it is not removed.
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
    : > "$state/running"
    # The container of a job of steps is started without anybody attached.
    [ "$2" = --attach ] || exit 0
    echo $$ > "$state/client"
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
    if [ -f "$state/stuck" ]; then
        echo "$*" >> "$state/refused"
        echo "removal is already in progress" >&2
        exit 1
    fi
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
    /// The server has ended the job, and says so when the runner asks.
    canceled: Arc<AtomicBool>,
    /// What was at work each time a runner said that the job has ended.
    finished: Arc<Mutex<Vec<Vec<String>>>>,
    /// The server is down for whoever reports the end of the job.
    refuses_the_end: Arc<AtomicBool>,
    /// The jobs each runner that stopped gave back.
    given_back: Arc<Mutex<Vec<String>>>,
}

impl Host {
    fn new(image: Option<&str>) -> Self {
        Self::with_timeout(image, 600)
    }

    fn with_timeout(image: Option<&str>, timeout: u64) -> Self {
        Self::of_a_server(image, timeout, Some(1), None)
    }

    /// Whose job is one step that ends at once, in a container.
    fn of_a_step() -> Self {
        let steps = serde_json::json!([{ "name": "Short", "run": "true" }]);
        Self::of_a_server(Some("alpine:3.20"), 600, Some(1), Some(steps))
    }

    /// Whose server is of v0.4.6: it counts no attempts and does not read which
    /// jobs a runner names, so a runner that stops gives back all it has there.
    fn of_an_old_server(image: Option<&str>) -> Self {
        Self::of_a_server(image, 600, None, None)
    }

    fn of_a_server(
        image: Option<&str>,
        timeout: u64,
        attempt: Option<i64>,
        steps: Option<serde_json::Value>,
    ) -> Self {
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
            "attempt": attempt,
            "name": "long",
            "script": [SCRIPT],
            "image": image,
            "variables": { "ROOT": root.path() },
            "cache_key": null,
            "cache_paths": null,
            "artifact_name": null,
            "artifact_paths": null,
            "steps": steps,
            "timeout": timeout
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let canceled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(Mutex::new(Vec::new()));
        let refuses_the_end = Arc::new(AtomicBool::new(false));
        let given_back = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(ServerState {
            job: Mutex::new(Some(job.to_string())),
            root: root.path().to_path_buf(),
            asked: asked.clone(),
            canceled: canceled.clone(),
            finished: finished.clone(),
            refuses_the_end: refuses_the_end.clone(),
            given_back: given_back.clone(),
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
            canceled,
            finished,
            refuses_the_end,
            given_back,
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

impl Runner {
    /// As systemd and `docker stop` do it.
    fn stop(&mut self) {
        let told = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()
            .unwrap();
        assert!(told.success());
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
    canceled: Arc<AtomicBool>,
    finished: Arc<Mutex<Vec<Vec<String>>>>,
    refuses_the_end: Arc<AtomicBool>,
    given_back: Arc<Mutex<Vec<String>>>,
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
            let active = !self.canceled.load(Ordering::SeqCst);
            ("200 OK", format!(r#"{{"active":{active}}}"#).into_bytes())
        } else if path.ends_with("/finish") {
            self.finished.lock().unwrap().push(at_work(&self.root));
            if self.refuses_the_end.load(Ordering::SeqCst) {
                ("503 Service Unavailable", Vec::new())
            } else {
                ("200 OK", b"{}".to_vec())
            }
        } else if path.ends_with("/deregister") {
            let held = head
                .lines()
                .find_map(|line| line.strip_prefix("x-plombir-git-runner-jobs:"))
                .unwrap_or_default();
            self.given_back
                .lock()
                .unwrap()
                .push(held.trim().to_string());
            ("200 OK", b"{}".to_vec())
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

/// The end of a job frees its concurrency group, so a runner that says it while
/// the container is at work lets the next deploy begin beside this one.
fn the_end_is_told_once_the_container_is_gone(host: &Host, stop: impl FnOnce()) {
    let state = host.root.path().join("docker-state");
    std::fs::write(state.join("stuck"), "").unwrap();
    let _runner = host.start_runner();
    host.wait_until("the start of the container", || {
        at_work(host.root.path()) == ["docker-state/client", "container"]
    });
    stop();
    host.wait_until("an attempt to remove the container", || {
        state.join("refused").exists()
    });
    std::fs::remove_file(state.join("stuck")).unwrap();

    host.wait_until("the end of the job", || {
        !host.finished.lock().unwrap().is_empty()
    });
    assert_eq!(
        host.finished.lock().unwrap()[0],
        Vec::<String>::new(),
        "the runner said that the job has ended while this was at work"
    );
}

#[test]
fn a_canceled_job_has_ended_once_its_container_is_gone() {
    let host = Host::new(Some("alpine:3.20"));
    the_end_is_told_once_the_container_is_gone(&host, || {
        host.canceled.store(true, Ordering::SeqCst);
    });
}

#[test]
fn a_job_out_of_time_has_ended_once_its_container_is_gone() {
    let host = Host::with_timeout(Some("alpine:3.20"), 3);
    the_end_is_told_once_the_container_is_gone(&host, || {});
}

#[test]
fn a_job_of_steps_has_ended_once_its_container_is_gone() {
    let host = Host::of_a_step();
    let state = host.root.path().join("docker-state");
    std::fs::write(state.join("stuck"), "").unwrap();
    let _runner = host.start_runner();
    // Where the steps run it is asked once, and then twenty times more.
    host.wait_until("a removal by the runner itself", || {
        std::fs::read_to_string(state.join("refused"))
            .is_ok_and(|refused| refused.lines().count() > 21)
    });
    assert_eq!(*host.finished.lock().unwrap(), Vec::<Vec<String>>::new());
    std::fs::remove_file(state.join("stuck")).unwrap();

    host.wait_until("the end of the job", || {
        !host.finished.lock().unwrap().is_empty()
    });
    assert_eq!(
        host.finished.lock().unwrap()[0],
        Vec::<String>::new(),
        "the runner said that the job has ended while this was at work"
    );
}

/// Nor does a runner say it that is told to stop meanwhile. The next one here
/// still finds the container, and removes it before it asks for work.
#[test]
fn a_runner_that_stops_beside_a_container_leaves_it_to_the_next_one() {
    let host = Host::new(Some("alpine:3.20"));
    let state = host.root.path().join("docker-state");
    std::fs::write(state.join("stuck"), "").unwrap();
    let mut runner = host.start_runner();
    host.wait_until("the start of the container", || {
        at_work(host.root.path()) == ["docker-state/client", "container"]
    });
    host.canceled.store(true, Ordering::SeqCst);
    host.wait_until("an attempt to remove the container", || {
        state.join("refused").exists()
    });
    runner.stop();
    assert_eq!(
        *host.finished.lock().unwrap(),
        Vec::<Vec<String>>::new(),
        "the runner said that the job has ended while this was at work"
    );

    std::fs::remove_file(state.join("stuck")).unwrap();
    let _next = host.start_runner();
    assert_eq!(host.at_work_when_asked(), Vec::<String>::new());
}

/// Stops a runner beside the container of its job; what it gave back.
fn given_back_beside_a_container(host: &Host) -> Vec<String> {
    std::fs::write(host.root.path().join("docker-state/stuck"), "").unwrap();
    let mut runner = host.start_runner();
    host.wait_until("the start of the container", || {
        at_work(host.root.path()) == ["docker-state/client", "container"]
    });
    runner.stop();
    assert_eq!(*host.finished.lock().unwrap(), Vec::<Vec<String>>::new());
    let given_back = host.given_back.lock().unwrap().clone();
    given_back
}

/// card_a1952ba0d806: another runner would start the job a second time beside
/// the container of the first.
#[test]
fn a_job_whose_container_is_at_work_is_not_given_back_by_a_stop() {
    let host = Host::new(Some("alpine:3.20"));
    assert_eq!(given_back_beside_a_container(&host), ["none"]);
}

/// W13B-R3: to a server of v0.4.6 "none" means all of them.
#[test]
fn a_job_whose_container_is_at_work_is_not_given_back_to_an_old_server() {
    let host = Host::of_an_old_server(Some("alpine:3.20"));
    assert_eq!(given_back_beside_a_container(&host), Vec::<String>::new());
}

/// Stops a runner in the middle of its script; what it gave back.
fn given_back_in_the_middle_of_a_script(host: &Host) -> Vec<String> {
    let mut runner = host.start_runner();
    host.wait_until("the start of the script", || {
        at_work(host.root.path()) == ["shell", "child"]
    });
    runner.stop();
    assert_eq!(host.finished.lock().unwrap().len(), 1);
    let given_back = host.given_back.lock().unwrap().clone();
    given_back
}

#[test]
fn a_job_whose_end_the_server_did_not_take_is_not_given_back_by_a_stop() {
    let host = Host::new(None);
    host.refuses_the_end.store(true, Ordering::SeqCst);
    assert_eq!(given_back_in_the_middle_of_a_script(&host), ["none"]);

    let host = Host::of_an_old_server(None);
    host.refuses_the_end.store(true, Ordering::SeqCst);
    assert_eq!(
        given_back_in_the_middle_of_a_script(&host),
        Vec::<String>::new(),
        "an old server puts the job back in the queue"
    );
}

/// It has the end of the job, so nothing is left to give back.
#[test]
fn a_runner_that_told_an_old_server_the_end_leaves_the_pool() {
    let host = Host::of_an_old_server(None);
    assert_eq!(given_back_in_the_middle_of_a_script(&host), ["none"]);
}
