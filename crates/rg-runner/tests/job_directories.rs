//! The directories a runner shares with its jobs, asked of the binary itself:
//! what a job leaves in the one of its steps is not followed out of it, and what
//! it leaves in the tool cache is there for its own ref only.
//!
//! The server is a stand-in that hands out jobs and keeps what the runner said
//! of their end. The jobs run on this machine, so they can look around in it.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[derive(Default)]
struct Server {
    jobs: Mutex<Vec<Value>>,
    ends: Mutex<Vec<Value>>,
    logs: Mutex<String>,
}

impl Server {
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
        let (status, answer) = if path.contains("/jobs/poll") {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.is_empty() {
                std::thread::sleep(Duration::from_millis(100));
                ("204 No Content", Vec::new())
            } else {
                ("200 OK", jobs.remove(0).to_string().into_bytes())
            }
        } else if path.ends_with("/workspace") {
            let archive = tar::Builder::new(Vec::new()).into_inner().unwrap();
            ("200 OK", archive)
        } else if path.ends_with("/status") {
            ("200 OK", br#"{"active":true}"#.to_vec())
        } else {
            if path.ends_with("/finish") {
                let end = serde_json::from_slice(&body).unwrap();
                self.ends.lock().unwrap().push(end);
            } else {
                let said = String::from_utf8_lossy(&body);
                self.logs.lock().unwrap().push_str(&said);
            }
            ("200 OK", b"{}".to_vec())
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            answer.len()
        );
        drop(stream.write_all(head.as_bytes()));
        drop(stream.write_all(&answer));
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

/// A job of steps, each a script, for `reference`.
fn job(reference: &str, event: &str, steps: &[&str]) -> Value {
    let steps: Vec<Value> = steps
        .iter()
        .enumerate()
        .map(|(number, run)| {
            json!({
                "name": format!("step {number}"),
                "run": run,
                "shell": "sh",
                "env": {},
                "continue_on_error": false,
                "secrets": []
            })
        })
        .collect();
    json!({
        "name": "job",
        "script": [],
        "image": null,
        "variables": { "CI_REF": reference, "CI_EVENT": event, "CI_REPOSITORY": "acme/app" },
        "cache_key": null,
        "cache_paths": null,
        "artifact_name": null,
        "artifact_paths": null,
        "timeout": 60,
        "steps": steps
    })
}

/// Have one runner do `jobs`, one after another, in `root`. How each ended, and
/// all that was said of them.
fn done(root: &std::path::Path, jobs: Vec<Value>) -> (Vec<String>, String) {
    done_with(root, jobs, &[])
}

/// [`done`] by a runner that is started with `arguments` too.
fn done_with(
    root: &std::path::Path,
    jobs: Vec<Value>,
    arguments: &[&str],
) -> (Vec<String>, String) {
    let server = Arc::new(Server::default());
    let many = jobs.len();
    *server.jobs.lock().unwrap() = jobs
        .into_iter()
        .zip(41..)
        .map(|(mut job, id)| {
            job["job_id"] = json!(id);
            job["attempt"] = json!(1);
            job["variables"]["ROOT"] = json!(root);
            job
        })
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let answering = server.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let server = answering.clone();
            std::thread::spawn(move || server.answer(stream));
        }
    });
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let log = std::fs::File::create(root.join("runner.log")).unwrap();
    let _runner = Runner(
        Command::new(env!("CARGO_BIN_EXE_plombir-git-runner"))
            .args(["run", "--server", &address])
            .args(["--runner-id", "7", "--token", "secret", "--config"])
            .arg(root.join("absent.toml"))
            .args(arguments)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", root)
            .env("TMPDIR", root.join("tmp"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while server.ends.lock().unwrap().len() < many {
        assert!(
            Instant::now() < deadline,
            "the jobs did not end; the runner said:\n{}",
            std::fs::read_to_string(root.join("runner.log")).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let ends = server
        .ends
        .lock()
        .unwrap()
        .iter()
        .map(|end| end["status"].as_str().unwrap().to_string())
        .collect();
    let logs = server.logs.lock().unwrap().clone();
    (ends, logs)
}

#[test]
fn what_a_step_leaves_is_not_followed_out_of_its_directory() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("marker");
    std::fs::write(&marker, "of-the-machine\n").unwrap();
    let main = "refs/heads/main";
    let leaves = [
        r#"rm "$GITHUB_STEP_SUMMARY"; ln -s "$ROOT/marker" "$GITHUB_STEP_SUMMARY""#,
        r#"rm "$GITHUB_OUTPUT"; mkfifo "$GITHUB_OUTPUT""#,
        r#"ln -s "$ROOT/marker" "$RUNNER_TEMP/step-2.sh""#,
        r#"ln -s "$ROOT/marker" "$RUNNER_TEMP/env-2""#,
    ];
    let jobs = leaves
        .iter()
        .map(|leave| job(main, "push", &[leave, "true"]))
        .collect();
    let (ends, logs) = done(root.path(), jobs);
    assert_eq!(ends, ["failed"; 4], "{logs}");
    assert!(!logs.contains("of-the-machine"), "{logs}");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "of-the-machine\n"
    );
}

/// What each of `jobs` finds in the tool cache, in order. A job is a ref, its
/// event and what the server says of the tool cache; it leaves its number.
fn found(jobs: &[(&str, &str, Option<Value>)]) -> Vec<String> {
    let root = tempfile::tempdir().unwrap();
    let jobs = jobs
        .iter()
        .enumerate()
        .map(|(number, (reference, event, told))| {
            let look = format!(
                r#"cd "$RUNNER_TOOL_CACHE"; ls > "$ROOT/found-{number}"; touch "{number}""#
            );
            let mut job = job(reference, event, &[&look]);
            if let Some(told) = told {
                job["tool_cache_ref"] = told.clone();
            }
            job
        })
        .collect::<Vec<_>>();
    let many = jobs.len();
    let (ends, logs) = done(root.path(), jobs);
    assert!(ends.iter().all(|end| end == "success"), "{ends:?}: {logs}");
    (0..many)
        .map(|number| {
            let found = root.path().join(format!("found-{number}"));
            let found = std::fs::read_to_string(found).unwrap();
            found.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .collect()
}

#[test]
fn a_ref_has_a_tool_cache_of_its_own() {
    let own = |reference: &str| Some(json!(reference));
    let (main, feature) = ("refs/heads/main", "refs/heads/feature");
    let (pull, fork) = ("refs/pull/3/head", "refs/pull/4/head");
    assert_eq!(
        found(&[
            (feature, "push", own(feature)),
            (main, "push", own(main)),
            (feature, "push", own(feature)),
            (pull, "pull_request", own(pull)),
            (pull, "pull_request", own(pull)),
            // The server says that this one keeps nothing.
            (fork, "pull_request", Some(Value::Null)),
            (fork, "pull_request", Some(Value::Null)),
            (main, "push", own(main)),
        ]),
        ["", "", "0", "", "3", "", "", "1"]
    );
}

/// card_278a118aff5a: a repository that was made again under the name of a deleted
/// one ran the tools the jobs of that one had left.
#[test]
fn a_repository_does_not_get_the_tools_of_another_with_its_name() {
    let main = "refs/heads/main";
    let root = tempfile::tempdir().unwrap();
    // The last two are of a server that does not say.
    let repositories = [Some(7), Some(8), Some(7), None, None];
    let jobs = repositories
        .iter()
        .enumerate()
        .map(|(number, repository)| {
            let look = format!(
                r#"cd "$RUNNER_TOOL_CACHE"; ls > "$ROOT/found-{number}"; touch "{number}""#
            );
            let mut job = job(main, "push", &[&look]);
            job["tool_cache_ref"] = json!(main);
            if let Some(repository) = repository {
                job["repository_id"] = json!(repository);
            }
            job
        })
        .collect();
    let (ends, logs) = done(root.path(), jobs);
    assert_eq!(ends, ["success"; 5], "{logs}");
    let found = [0, 1, 2, 3, 4].map(|number| {
        let found = root.path().join(format!("found-{number}"));
        std::fs::read_to_string(found).unwrap().trim().to_string()
    });
    assert_eq!(found, ["", "", "0", "", "3"]);
}

/// The server of v0.4.6 says nothing of the tool cache, so not whether a pull
/// request comes from a fork either.
#[test]
fn a_ref_has_a_tool_cache_of_its_own_beside_an_old_server() {
    let (main, feature) = ("refs/heads/main", "refs/heads/feature");
    let pull = "refs/pull/3/head";
    assert_eq!(
        found(&[
            (feature, "push", None),
            (main, "push", None),
            (feature, "push", None),
            (pull, "pull_request", None),
            (pull, "pull_request", None),
            (main, "push", None),
        ]),
        ["", "", "0", "", "", "1"]
    );
}

/// card_19199d89beca: a server that names the default branch has the first job of
/// another one find the tools that are there, and the default branch keeps its own.
#[test]
fn a_new_branch_begins_with_the_tools_of_the_default_one() {
    let root = tempfile::tempdir().unwrap();
    let install = |version: &str| {
        format!(
            r#"cd "$RUNNER_TOOL_CACHE"; mkdir -p node/{version}/x64; touch node/{version}/x64.complete"#
        )
    };
    let look = |name: &str| format!(r#"ls "$RUNNER_TOOL_CACHE/node" | xargs > "$ROOT/{name}""#);
    let (main, feature) = ("refs/heads/main", "refs/heads/feature");
    let jobs = [
        (main, install("20")),
        (feature, look("first")),
        (feature, install("22")),
        (feature, look("own")),
        (main, look("main")),
    ]
    .into_iter()
    .map(|(reference, script)| {
        let mut job = job(reference, "push", &[&script]);
        job["tool_cache_ref"] = json!(reference);
        job["tool_cache_default_ref"] = json!(main);
        job
    })
    .collect();
    let (ends, logs) = done(root.path(), jobs);
    assert_eq!(ends, ["success"; 5], "{logs}");
    let found = ["first", "own", "main"]
        .map(|name| std::fs::read_to_string(root.path().join(name)).unwrap());
    assert_eq!(found, ["20\n", "20 22\n", "20\n"]);
}

/// card_1bb5154673ff: what the runner saw when it started may be another directory a
/// week later. It looks before each job, and goes on once they are its own again.
#[test]
fn a_job_does_not_run_where_everybody_may_write_by_now() {
    let root = tempfile::tempdir().unwrap();
    let main = "refs/heads/main";
    let own = "$ROOT/tmp/plombir-git-runner";
    let jobs = [
        format!(r#"echo first >> "$ROOT/ran"; chmod 777 "{own}""#),
        r#"echo second >> "$ROOT/ran""#.to_string(),
    ]
    .map(|script| job(main, "push", &[&script]));
    let (ends, logs) = done(root.path(), jobs.into());
    assert_eq!(ends, ["success", "failed"], "{logs}");
    assert!(logs.contains("every account of this machine"), "{logs}");
    let ran = std::fs::read_to_string(root.path().join("ran")).unwrap();
    assert_eq!(ran, "first\n");
}

/// card_5e618eeab68f: the caches of all branches have one limit. The branch no job
/// was for lately loses its tools, and the default one keeps them.
#[test]
fn the_tool_caches_together_take_no_more_than_the_operator_allows() {
    let root = tempfile::tempdir().unwrap();
    let main = "refs/heads/main";
    let install = r#"mkdir -p "$RUNNER_TOOL_CACHE/node/22"; head -c 1048576 /dev/urandom > "$RUNNER_TOOL_CACHE/node/22/node""#;
    let look = |name: &str| format!(r#"ls "$RUNNER_TOOL_CACHE" | xargs > "$ROOT/{name}""#);
    let jobs = [
        (main, install.to_string()),
        ("refs/heads/first", install.to_string()),
        ("refs/heads/second", install.to_string()),
        // A little more than three MiB by now, and there is room for three.
        ("refs/heads/third", "true".to_string()),
        ("refs/heads/first", look("first")),
        ("refs/heads/second", look("second")),
        (main, look("main")),
    ]
    .into_iter()
    .map(|(reference, script)| {
        let mut job = job(reference, "push", &[&script]);
        job["tool_cache_ref"] = json!(reference);
        job["tool_cache_default_ref"] = json!(main);
        job
    })
    .collect();
    let (ends, logs) = done_with(root.path(), jobs, &["--tool-cache-max-mb", "3"]);
    assert_eq!(ends, ["success"; 7], "{logs}");
    let found = ["first", "second", "main"]
        .map(|name| std::fs::read_to_string(root.path().join(name)).unwrap());
    assert_eq!(found, ["\n", "node\n", "node\n"]);
}
