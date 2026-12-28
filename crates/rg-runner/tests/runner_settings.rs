//! The binary beside a stand-in server that writes down what it is asked: what an
//! operator's settings make of a job, whichever server hands it out.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Writes down that it was called, and answers nothing.
const CALLED: &str = "#!/bin/sh\necho \"$0 $*\" >> \"$(dirname \"$0\")/../called\"\n";

struct Asked {
    path: String,
    head: String,
    body: String,
}

struct Host {
    root: tempfile::TempDir,
    server: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Host {
    /// Whose server hands out `job` once, to whoever asks first. The job reads the
    /// directory of this host as `$ROOT`.
    fn new(mut job: serde_json::Value) -> Self {
        let root = tempfile::tempdir().unwrap();
        job["variables"] = serde_json::json!({ "ROOT": root.path() });
        for directory in ["bin", "tmp"] {
            std::fs::create_dir(root.path().join(directory)).unwrap();
        }
        for program in ["docker", "node"] {
            let program = root.path().join("bin").join(program);
            std::fs::write(&program, CALLED).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let job = Arc::new(Mutex::new(Some(job.to_string())));
        std::thread::spawn({
            let asked = asked.clone();
            move || {
                for stream in listener.incoming().flatten() {
                    let (asked, job) = (asked.clone(), job.clone());
                    std::thread::spawn(move || answer(stream, &asked, &job));
                }
            }
        });
        Self {
            root,
            server,
            asked,
        }
    }

    fn start_runner(&self, arguments: &[&str]) -> Runner {
        self.start_runner_with(arguments, &[])
    }

    fn start_runner_with(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Runner {
        let root = self.root.path();
        let path = std::env::var("PATH").unwrap();
        let log = std::fs::File::create(root.join("runner.log")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_plombir-git-runner"));
        command
            .args(["run", "--server", &self.server])
            .args(arguments)
            .env_clear()
            .env("PATH", format!("{}:{path}", root.join("bin").display()))
            .env("HOME", root)
            .env("TMPDIR", root.join("tmp"))
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        Runner(command.spawn().unwrap())
    }

    /// The first request to a path that ends with `end`, once there is one:
    /// `read` says what the test needs of it.
    fn asked_for<T>(&self, end: &str, read: impl Fn(&Asked) -> T) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(asked) = self
                .asked
                .lock()
                .unwrap()
                .iter()
                .find(|asked| asked.path.ends_with(end))
            {
                return read(asked);
            }
            assert!(
                Instant::now() < deadline,
                "nobody asked for {end}; the runner said:\n{}",
                std::fs::read_to_string(self.root.path().join("runner.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Killed at the latest when the test ends.
struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

fn answer(mut stream: TcpStream, asked: &Mutex<Vec<Asked>>, job: &Mutex<Option<String>>) {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, length)| length.trim().parse().unwrap());
    let mut body = vec![0; length];
    if stream.read_exact(&mut body).is_err() {
        return;
    }
    let path = head.split_whitespace().nth(1).unwrap();
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    let (status, answer) = if path.ends_with("/jobs/poll") {
        match job.lock().unwrap().take() {
            Some(job) => ("200 OK", job.into_bytes()),
            None => {
                std::thread::sleep(Duration::from_millis(100));
                ("204 No Content", Vec::new())
            }
        }
    } else if path.ends_with("/workspace") {
        let archive = tar::Builder::new(Vec::new()).into_inner().unwrap();
        ("200 OK", archive)
    } else {
        ("200 OK", br#"{"active":true}"#.to_vec())
    };
    asked.lock().unwrap().push(Asked {
        path: path.to_string(),
        head: head.clone(),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        answer.len()
    );
    drop(stream.write_all(head.as_bytes()));
    drop(stream.write_all(&answer));
}

/// A job without an image, with `more` in it, as a server of v0.4.6 hands it out.
fn job_on_the_host(more: serde_json::Value) -> serde_json::Value {
    let mut job = serde_json::json!({
        "job_id": 41,
        "name": "on the host",
        "script": ["touch \"$ROOT/ran\""],
        "image": null,
        "cache_key": null,
        "cache_paths": null,
        "artifact_name": null,
        "artifact_paths": null,
        "timeout": 60
    });
    job.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    job
}

const IDENTITY: [&str; 6] = [
    "--runner-id",
    "7",
    "--token",
    "secret",
    "--config",
    "/nonexistent/runner.toml",
];

/// card_ab2bedfb9fe3: an older server does not know the setting and hands out a
/// job without an image. Nothing of it runs on this machine, whatever it is made
/// of, and its log says why and what to do.
#[test]
fn a_job_without_an_image_runs_nothing_on_a_containers_only_runner() {
    let javascript = serde_json::json!({
        "name": "action",
        "run": "",
        "action": {
            "files": { "kind": "workspace", "path": "." },
            "repository": "",
            "git_ref": "",
            "using": "node20",
            "entry": "index.js",
            "state": "a"
        }
    });
    for (case, more) in [
        ("script", serde_json::json!({})),
        (
            "steps",
            serde_json::json!({ "steps": [{ "name": "one", "run": "touch \"$ROOT/ran\"" }] }),
        ),
        ("action", serde_json::json!({ "steps": [javascript] })),
        (
            "services",
            serde_json::json!({
                "steps": [{ "name": "one", "run": "touch \"$ROOT/ran\"" }],
                "services": [{ "key": "db", "image": "postgres:16" }]
            }),
        ),
    ] {
        let host = Host::new(job_on_the_host(more));
        let mut arguments = IDENTITY.to_vec();
        arguments.push("--containers-only");
        let _runner = host.start_runner(&arguments);

        let end = host.asked_for("/finish", |asked| asked.body.clone());
        let end: serde_json::Value = serde_json::from_str(&end).unwrap();
        assert_eq!(end["status"], "failed", "{case}: {end}");
        let log = host.asked_for("/log", |asked| asked.body.clone());
        assert!(
            log.contains("containers_only") && log.contains("`image:`"),
            "{case}: {log}"
        );
        assert!(!host.root.path().join("ran").exists(), "{case}: it ran");
        let called = std::fs::read_to_string(host.root.path().join("called")).unwrap_or_default();
        assert!(!called.contains("/node "), "{case}: {called}");
        assert!(!called.contains("postgres"), "{case}: {called}");
    }
}

/// The setting is off by default, and then such a job runs as it always has.
#[test]
fn a_job_without_an_image_runs_on_the_host_by_default() {
    let host = Host::new(job_on_the_host(serde_json::json!({})));
    let _runner = host.start_runner(&IDENTITY);

    let poll = host.asked_for("/jobs/poll", |asked| asked.head.to_ascii_lowercase());
    assert!(!poll.contains("containers-only"), "{poll}");
    let end = host.asked_for("/finish", |asked| asked.body.clone());
    let end: serde_json::Value = serde_json::from_str(&end).unwrap();
    assert_eq!(end["status"], "success", "{end}");
    assert!(host.root.path().join("ran").exists());
}

/// card_8bfd960a902f: every account of the machine can read the command line of a
/// process. A runner starts with its id and token in the environment alone, and
/// its jobs do not find them in theirs. The flags go first, and the config file last.
#[test]
fn a_runner_takes_its_identity_from_the_environment() {
    let environment = [
        ("PLOMBIR_GIT_RUNNER_ID", "8"),
        ("PLOMBIR_GIT_RUNNER_TOKEN", "of-the-environment"),
    ];
    for (more, flags, asks_as, token) in [
        (
            serde_json::json!({ "script": ["env > \"$ROOT/found\""] }),
            &[][..],
            "/runners/8/jobs/poll",
            "of-the-environment",
        ),
        (
            serde_json::json!({ "steps": [{ "name": "one", "run": "env > \"$ROOT/found\"" }] }),
            &IDENTITY[..4],
            "/runners/7/jobs/poll",
            "secret",
        ),
    ] {
        let host = Host::new(job_on_the_host(more));
        let config = host.root.path().join("runner.toml");
        std::fs::write(&config, "runner_id = 9\ntoken = \"of-the-file\"\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut arguments = flags.to_vec();
        arguments.extend(["--config", config.to_str().unwrap()]);
        let runner = host.start_runner_with(&arguments, &environment);

        let head = host.asked_for(asks_as, |asked| asked.head.clone());
        assert!(head.contains(token), "{head}");
        let command = std::fs::read(format!("/proc/{}/cmdline", runner.0.id())).unwrap();
        let command = String::from_utf8_lossy(&command).into_owned();
        assert!(!command.contains("of-the-environment"), "{command}");

        let end = host.asked_for("/finish", |asked| asked.body.clone());
        assert!(end.contains("success"), "{end}");
        let found = std::fs::read_to_string(host.root.path().join("found")).unwrap();
        assert!(!found.contains("PLOMBIR_GIT_RUNNER"), "{found}");
    }
}

/// card_278a118aff5a: a runner that cannot work in the directory of the jobs ends
/// with what is wrong and what to do, and takes no job to fail it there. A file in
/// the way stands for a directory of another account: it stops root as well.
#[test]
fn a_runner_that_cannot_work_in_the_jobs_directory_takes_no_job() {
    let host = Host::new(job_on_the_host(serde_json::json!({})));
    let in_the_way = host.root.path().join("tmp/plombir-git-runner");
    std::fs::write(&in_the_way, "").unwrap();
    let mut runner = host.start_runner(&IDENTITY);

    let deadline = Instant::now() + Duration::from_secs(30);
    let ended = loop {
        if let Some(ended) = runner.0.try_wait().unwrap() {
            break ended;
        }
        assert!(Instant::now() < deadline, "the runner goes on");
        std::thread::sleep(Duration::from_millis(20));
    };
    let said = std::fs::read_to_string(host.root.path().join("runner.log")).unwrap();
    assert!(!ended.success(), "{said}");
    assert!(said.contains(in_the_way.to_str().unwrap()), "{said}");
    assert!(said.contains("TMPDIR"), "{said}");
    assert!(host.asked.lock().unwrap().is_empty(), "{said}");
}

/// A configuration file with `images` in it, which only its owner may read.
fn settings(host: &Host, images: &str) -> String {
    let path = host.root.path().join("runner.toml");
    let text = format!("runner_id = 7\ntoken = \"secret\"\nlabel_images = {images}\n");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.to_string_lossy().into_owned()
}

/// card_281ac9c66bdf: a job that names no image and asks for a label with one is a
/// job in a container, whether or not this runner runs jobs on its machine. Its log
/// says where the image is from, and nothing of it runs here.
#[test]
fn a_job_without_an_image_runs_in_that_of_its_label() {
    for contained in [false, true] {
        let more = serde_json::json!({ "tags": ["self-hosted", "UBUNTU-latest"] });
        let host = Host::new(job_on_the_host(more));
        let config = settings(&host, r#"{ "ubuntu-latest" = "node:22-bookworm" }"#);
        let mut arguments = vec!["--config", config.as_str()];
        arguments.extend(contained.then_some("--containers-only"));
        let _runner = host.start_runner(&arguments);

        let poll = host.asked_for("/jobs/poll", |asked| asked.head.to_ascii_lowercase());
        let named = "x-plombir-git-runner-image-labels: [\"ubuntu-latest\"]";
        assert_eq!(poll.contains(named), contained, "{poll}");
        let log = host.asked_for("/log", |asked| asked.body.clone());
        assert!(
            log.contains("runs in `node:22-bookworm`, the image of its label `ubuntu-latest`"),
            "{log}"
        );
        assert!(
            !host.root.path().join("ran").exists(),
            "{contained}: it ran"
        );
        let called = std::fs::read_to_string(host.root.path().join("called")).unwrap_or_default();
        assert!(called.contains("node:22-bookworm"), "{called}");
    }
}

/// Other jobs are what they were: one of another label runs on the machine or is
/// refused, and one that names an image runs in that.
#[test]
fn an_image_of_a_label_is_only_for_the_jobs_that_ask_for_it() {
    for (more, runs) in [
        (serde_json::json!({ "tags": ["linux"] }), true),
        (serde_json::json!({ "tags": [] }), true),
        (
            serde_json::json!({ "tags": ["ubuntu-latest"], "image": "alpine:3" }),
            false,
        ),
    ] {
        let host = Host::new(job_on_the_host(more.clone()));
        let config = settings(&host, r#"{ "ubuntu-latest" = "node:22-bookworm" }"#);
        let _runner = host.start_runner(&["--config", &config]);
        host.asked_for("/finish", |_| ());
        assert_eq!(host.root.path().join("ran").exists(), runs, "{more}");
        let called = std::fs::read_to_string(host.root.path().join("called")).unwrap_or_default();
        assert!(!called.contains("node:22-bookworm"), "{more}: {called}");
    }
}

/// An older server does not say what a job asks for, so the runner cannot tell
/// whether the job has an image: it runs nothing of it on this machine.
#[test]
fn a_job_whose_labels_are_not_said_does_not_run_where_labels_have_images() {
    let host = Host::new(job_on_the_host(serde_json::json!({})));
    let config = settings(&host, r#"{ "ubuntu-latest" = "node:22-bookworm" }"#);
    let _runner = host.start_runner(&["--config", &config]);
    let end = host.asked_for("/finish", |asked| asked.body.clone());
    let end: serde_json::Value = serde_json::from_str(&end).unwrap();
    assert_eq!(end["status"], "failed", "{end}");
    let log = host.asked_for("/log", |asked| asked.body.clone());
    assert!(
        log.contains("label_images") && log.contains("Upgrade the server"),
        "{log}"
    );
    assert!(!host.root.path().join("ran").exists(), "it ran");
}
