//! The runner that the compose files offer, commented out, starts with the
//! command written there.
//!
//! It used to refuse: the server is another container, so its address is plain
//! HTTP to a remote host (card_f6a0ba938d22). What the example shares with the
//! server is `scripts/deploy-runner-example-contract-check.mjs`.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// What Compose puts in the place of `value`.
fn filled_in(value: &str) -> String {
    if value.starts_with("${PLOMBIR_GIT_RUNNER_ID") {
        "7".to_string()
    } else if value.starts_with("${PLOMBIR_GIT_RUNNER_TOKEN") {
        TOKEN.to_string()
    } else {
        value.to_string()
    }
}

const TOKEN: &str = "example-token";

/// The `environment:` of the example's service, one variable a line.
fn example_environment(compose: &str) -> Vec<(String, String)> {
    compose
        .lines()
        .filter_map(|line| line.strip_prefix("  # "))
        .skip_while(|line| line.trim() != "runner:")
        .skip_while(|line| line.trim() != "environment:")
        .skip(1)
        .map_while(|line| line.strip_prefix("    ")?.split_once(": "))
        .map(|(name, value)| (name.trim().to_string(), filled_in(value)))
        .collect()
}

/// The arguments of the example's `plombir-git-runner run`, one flag a line in
/// the file, with the values Compose would put there.
fn example_arguments(compose: &str) -> Vec<String> {
    let mut lines = compose
        .lines()
        .map(|line| line.trim_start().trim_start_matches('#').trim())
        .skip_while(|line| *line != "plombir-git-runner run");
    assert!(lines.next().is_some(), "the example has no `run` command");
    let mut arguments = vec!["run".to_string()];
    for line in lines.take_while(|line| line.starts_with("--")) {
        let (flag, value) = match line.split_once(' ') {
            Some((flag, value)) => (flag, Some(value)),
            None => (line, None),
        };
        arguments.push(flag.to_string());
        arguments.extend(value.map(filled_in));
    }
    arguments
}

/// Start the runner with `arguments` and `environment`, until it says that it started or ends.
fn start(arguments: &[String], environment: Vec<(String, String)>) -> (bool, String) {
    let dir = tempfile::tempdir().expect("a working directory");
    start_in(dir.path(), arguments, environment)
}

/// [`start`] with `dir` for its home and its temporary files.
fn start_in(
    dir: &std::path::Path,
    arguments: &[String],
    environment: Vec<(String, String)>,
) -> (bool, String) {
    // An empty `PATH`: the runner must not find the Docker of this machine.
    let mut child = Command::new(env!("CARGO_BIN_EXE_plombir-git-runner"))
        .args(arguments)
        .env_clear()
        .env("PATH", dir)
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run plombir-git-runner");

    let (said, hear) = mpsc::channel();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let also_said = said.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if said.send(line).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if also_said.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut output = String::new();
    let mut started = false;
    // Ends on a dropped channel too: the runner is gone and has said it all.
    while let Ok(line) = hear.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        output.push_str(&line);
        output.push('\n');
        if line.starts_with("Runner ") && line.contains(" started ") {
            started = true;
            break;
        }
    }
    child.kill().expect("stop the runner");
    child.wait().expect("the runner ends");
    (started, output)
}

const EXAMPLES: [(&str, &str); 2] = [
    (
        "deploy/docker-compose.hostdir.yml",
        include_str!("../../../deploy/docker-compose.hostdir.yml"),
    ),
    (
        "deploy/docker-compose.yml",
        include_str!("../../../deploy/docker-compose.yml"),
    ),
];

#[test]
fn the_runner_of_the_compose_examples_starts_as_written() {
    for (file, compose) in EXAMPLES {
        let arguments = example_arguments(compose);
        assert!(
            arguments
                .iter()
                .any(|argument| argument == "http://plombir-git:8080"),
            "{file}: the example talks to another server: {arguments:?}"
        );
        // Every account of the machine can read a command line (card_8bfd960a902f).
        assert!(
            !arguments.iter().any(|argument| argument.contains(TOKEN)),
            "{file}: the token is in the command: {arguments:?}"
        );
        let environment = example_environment(compose);
        assert!(
            environment.iter().any(|(_, value)| value == TOKEN),
            "{file}: the runner does not get its token: {environment:?}"
        );
        let (started, output) = start(&arguments, environment);
        assert!(
            started,
            "{file}: the runner did not start with {arguments:?}:\n{output}"
        );
    }
}

/// card_1bb5154673ff: a container that is started again, and a service of the
/// machine, find what an earlier version left in a `/tmp` that everybody may write
/// to. They go on there. In a directory that everybody may write to, neither does.
#[cfg(unix)]
#[test]
fn the_runner_starts_where_an_earlier_one_worked_but_not_where_all_may_write() {
    use std::os::unix::fs::PermissionsExt as _;

    let allow = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for (file, compose) in EXAMPLES {
        let arguments = example_arguments(compose);
        let temp = tempfile::tempdir().unwrap();
        allow(temp.path(), 0o1777);
        let start = || start_in(temp.path(), &arguments, example_environment(compose));
        let (started, output) = start();
        assert!(started, "{file}: {output}");
        let own = temp.path().join("plombir-git-runner");
        let (jobs, tools) = (own.join("jobs"), own.join("tool-caches"));
        // By the umask of the service, of a container and of a login.
        for mode in [0o700, 0o755, 0o775] {
            for directory in [&own, &jobs, &tools] {
                allow(directory, mode);
            }
            let (started, output) = start();
            assert!(started, "{file}, {mode:o}: {output}");
        }
        for directory in [&own, &jobs, &tools] {
            allow(directory, 0o777);
            let (started, output) = start();
            assert!(!started, "{file}: it works in {}", directory.display());
            assert!(
                output.contains(&directory.display().to_string()),
                "{output}"
            );
            assert!(output.contains("TMPDIR"), "{output}");
            allow(directory, 0o700);
        }
    }
}
