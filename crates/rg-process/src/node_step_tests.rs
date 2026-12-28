//! A JavaScript action in a job's container, whatever shell the image has: it
//! gets every input by its name, and is stopped with what it started.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::ci_steps::{
    run_steps, ActionFiles, ActionStep, JobSupport, Silent, StepBackend, StepOutcome, StepRun,
    StepSpec, StepsResult, CONTAINER_TEMP,
};
use crate::docker_job::{job_user, kill_exec_step, start_steps_container, JobContainer, JobLimits};

const PRE: &str = "
const fs = require('fs');
fs.appendFileSync(process.env.GITHUB_STATE, 'made-by=pre\\ncache.hit=yes\\n');
console.log('pre [' + process.env['INPUT_NODE-VERSION'] + ']');
";

/// What it starts itself has the input as well.
const MAIN: &str = "
const { execFileSync } = require('child_process');
console.log('main [' + process.env['INPUT_NODE-VERSION'] + '] [' + process.env['STATE_made-by'] + ']');
console.log('dots [' + process.env['INPUT_FOO.BAR'] + '] [' + process.env['STATE_cache.hit'] + ']');
const child = execFileSync(process.execPath, ['-p', `process.env['INPUT_NODE-VERSION']`]);
console.log('child [' + String(child).trim() + ']');
";

const POST: &str = "
console.log('post [' + process.env['INPUT_NODE-VERSION'] + '] [' + process.env['STATE_made-by'] + ']');
";

/// Two processes write to the workspace every so often: one as any child does,
/// and one that has left the action's process group and environment.
const HANG: &str = "
const { spawn } = require('child_process');
const beat = name => `while :; do echo beat >> /workspace/${name}; sleep 0.2; done`;
spawn('sh', ['-c', beat('child')], { stdio: 'ignore' });
spawn('sh', ['-c', beat('detached')], { stdio: 'ignore', detached: true, env: {} }).unref();
process.title = 'something else';
require('fs').writeFileSync('/workspace/pid', String(process.pid));
setInterval(() => {}, 1000);
";

/// It is gone at once; what it started, in the same process group, has its output.
const ORPHAN: &str = "
const { spawn } = require('child_process');
const beat = 'while :; do echo beat >> /workspace/orphan; sleep 0.2; done';
spawn('sh', ['-c', beat], { stdio: 'inherit' }).unref();
process.exit(0);
";

fn action(name: &str, entry: &str) -> StepSpec {
    StepSpec {
        name: name.into(),
        id: None,
        run: String::new(),
        shell: None,
        working_directory: None,
        env: BTreeMap::from([
            ("INPUT_NODE-VERSION".into(), "20.18.0".into()),
            ("INPUT_FOO.BAR".into(), "two".into()),
        ]),
        continue_on_error: false,
        timeout_minutes: None,
        condition: None,
        secrets: BTreeSet::new(),
        action: Some(ActionStep {
            files: ActionFiles::Workspace {
                path: "action".into(),
            },
            repository: "acme/js".into(),
            git_ref: "v1".into(),
            using: "node20".into(),
            entry: entry.into(),
            state: "use-1".into(),
        }),
        reads_env: None,
    }
}

fn script(name: &str, run: &str) -> StepSpec {
    StepSpec {
        run: run.into(),
        env: BTreeMap::new(),
        condition: Some("always()".into()),
        action: None,
        ..action(name, "")
    }
}

/// A container of a job, removed as a runner removes it.
struct Container {
    root: tempfile::TempDir,
    name: String,
    path: String,
}

impl Container {
    async fn start(image: &str, number: usize) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(workspace.join("action")).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        for (name, body) in [
            ("pre.js", PRE),
            ("main.js", MAIN),
            ("post.js", POST),
            ("hang.js", HANG),
            ("orphan.js", ORPHAN),
        ] {
            std::fs::write(workspace.join("action").join(name), body).unwrap();
        }
        let name = format!("plombir-git-node-test-{}-{number}", std::process::id());
        let (user, _) = job_user(OsStr::new("docker")).await;
        let started = start_steps_container(
            "docker",
            &JobContainer {
                name: &name,
                image,
                script: "",
                workspace: &workspace,
                user,
                variables: &[],
                limits: &JobLimits::default(),
                temp: Some(&temp),
                actions: None,
                network: None,
                tool_cache: None,
                proxy: None,
                home: Default::default(),
            },
        )
        .await;
        let path = match started {
            Ok(started) => started.path,
            Err(failed) => panic!("{image} did not start: {}", failed.log),
        };
        Self { root, name, path }
    }

    fn workspace(&self) -> PathBuf {
        self.root.path().join("workspace")
    }

    async fn run(&self, steps: &[StepSpec]) -> StepsResult {
        let temp = self.root.path().join("temp");
        // The files of the steps of an earlier run have the same names. The directory
        // itself is the one the container has.
        for file in std::fs::read_dir(&temp).unwrap() {
            std::fs::remove_file(file.unwrap().path()).unwrap();
        }
        let temp = temp.as_path();
        run_steps(
            &StepRun {
                steps,
                job_env: &[("CI".to_string(), "true".to_string())],
                workspace: &self.workspace(),
                temp,
                actions: temp,
                fetched: temp,
                backend: StepBackend::Docker {
                    program: OsStr::new("docker"),
                    container: &self.name,
                    path: self.path.clone(),
                    home: Default::default(),
                },
                mask: &crate::log_mask::LogMask::new(&[]),
                minute: Duration::from_secs(5),
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport::default(),
            },
            &mut Silent,
        )
        .await
    }

    fn remove(&self) {
        docker(&["rm", "-f", &self.name], "");
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        self.remove();
    }
}

fn docker(args: &[&str], input: &str) {
    let mut client = Command::new("docker")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    client
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = client.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() || said.contains("No such container"),
        "docker {args:?}: {said}"
    );
}

/// Whether what `name` is written to by is still at it.
async fn beats(workspace: &Path, name: &str) -> bool {
    let size = || std::fs::metadata(workspace.join(name)).map_or(0, |file| file.len());
    let before = size();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    size() > before
}

#[tokio::test]
#[ignore = "needs a Docker daemon and the node:22-bookworm-slim, node:22-alpine and alpine:3.20 images"]
async fn an_action_gets_its_inputs_and_is_stopped_whatever_shell_the_image_has() {
    // Each looks after its health all the time. Of the images with Node, none has
    // bash for its `sh`.
    let images = [
        ("dash", "node:22-bookworm-slim", "true"),
        ("busybox", "node:22-alpine", "true"),
        ("bash", "node:22-bookworm-slim", "ln -sf bash /bin/sh"),
    ];
    for (number, (shell, from, change)) in images.into_iter().enumerate() {
        let image = format!("plombir-git-node-test-{shell}-{}", std::process::id());
        let image = image.as_str();
        docker(
            &["build", "-q", "-t", image, "-"],
            &format!(
                "FROM {from}\nRUN {change}\n\
                 HEALTHCHECK --interval=1s CMD echo beat >> /workspace/health\n"
            ),
        );
        let container = Container::start(image, number).await;
        let workspace = container.workspace();

        // By name, before the action, in it, and after it.
        let run = container
            .run(&[
                action("Pre", "pre.js"),
                action("Main", "main.js"),
                action("Post", "post.js"),
            ])
            .await;
        for said in [
            "pre [20.18.0]",
            "main [20.18.0] [pre]",
            "dots [two] [yes]",
            "child [20.18.0]",
            "post [20.18.0] [pre]",
        ] {
            assert!(run.log.contains(said), "{image}, {said}: {}", run.log);
        }

        // Out of its time: the action goes with its children, the container and
        // the steps after it stay.
        let mut hang = action("Hang", "hang.js");
        hang.timeout_minutes = Some(1);
        let look = "if kill -0 \"$(cat /workspace/pid)\" 2>/dev/null; then echo alive; \
                    else echo gone; fi";
        let run = container.run(&[hang, script("Look", look)]).await;
        assert_eq!(run.steps[0].outcome, StepOutcome::Failure, "{image}");
        assert!(
            run.steps[0].log.contains("timeout-minutes"),
            "{image}: {}",
            run.log
        );
        assert!(run.steps[1].log.contains("gone"), "{image}: {}", run.log);
        assert!(
            !beats(&workspace, "child").await,
            "{image}: a child is left"
        );

        // When only its child is left, that is found by the step it is of. A Docker
        // that waits for the child, which holds the output, runs out of time.
        let mut steps = vec![script("Before", "true"); 11];
        let mut orphan = action("Orphan", "orphan.js");
        orphan.timeout_minutes = Some(1);
        steps.push(orphan);
        let run = container.run(&steps).await;
        assert!(workspace.join("orphan").exists(), "{image}: {}", run.log);
        if run.steps[11].outcome == StepOutcome::Success {
            let kill = |step: usize| {
                let output = format!("{CONTAINER_TEMP}/output-{step}");
                let name = container.name.as_str();
                async move { kill_exec_step("docker", name, &output).await }
            };
            kill(1).await;
            assert!(
                beats(&workspace, "orphan").await,
                "{image}: stopped with another step"
            );
            kill(12).await;
        }
        assert!(
            !beats(&workspace, "orphan").await,
            "{image}: the child of an action that ended is left"
        );

        // The job is cancelled in the middle of it.
        let hang = [action("Hang", "hang.js")];
        let cancelled = tokio::time::timeout(Duration::from_secs(5), container.run(&hang)).await;
        assert!(cancelled.is_err(), "{image}: the action ended by itself");
        assert!(
            beats(&workspace, "child").await,
            "{image}: it never started"
        );
        container.remove();
        for name in ["child", "detached"] {
            assert!(!beats(&workspace, name).await, "{image}: {name} is left");
        }
        assert!(
            !workspace.join("health").exists(),
            "{image}: a check of its health ran beside the steps"
        );
        docker(&["image", "rm", "-f", image], "");
    }

    let container = Container::start("alpine:3.20", images.len()).await;
    let run = container.run(&[action("Main", "main.js")]).await;
    assert_eq!(run.steps[0].outcome, StepOutcome::Failure);
    assert!(run.log.contains("there is no `node`"), "{}", run.log);
}

/// As root of a rootless daemon a job owns what it unpacks: tar is told not to
/// give it to the owner an archive names. What the image or the step has for tar is
/// kept.
#[tokio::test]
#[ignore = "needs a Docker daemon and the node:22-bookworm-slim image"]
async fn tar_unpacks_the_files_of_another_owner() {
    let own = format!("plombir-git-node-test-tar-{}", std::process::id());
    docker(
        &["build", "-q", "-t", &own, "-"],
        "FROM node:22-bookworm-slim\nENV TAR_OPTIONS=--no-same-owner\\ --mode=a+r\n",
    );
    let unpack = "mkdir in && echo unpacked > in/file && \
                  tar --owner=1001 --group=127 -cf made.tar in && rm -r in && \
                  tar -xf made.tar && cat in/file && echo \"[$TAR_OPTIONS]\"";
    let mut other = script("Other", "echo \"step [$TAR_OPTIONS]\"");
    other.env = BTreeMap::from([("TAR_OPTIONS".into(), "--verbose".into())]);
    let (user, _) = job_user(OsStr::new("docker")).await;
    let ours = if user.as_deref() == Some("0:0") {
        "[--no-same-owner]"
    } else {
        "[]"
    };
    for (number, (image, options)) in [
        ("node:22-bookworm-slim", ours),
        (own.as_str(), "[--no-same-owner --mode=a+r]"),
    ]
    .into_iter()
    .enumerate()
    {
        let container = Container::start(image, 10 + number).await;
        let run = container
            .run(&[script("Unpack", unpack), other.clone()])
            .await;
        assert_eq!(run.exit_code, 0, "{image}: {}", run.log);
        for said in ["unpacked", options] {
            assert!(run.steps[0].log.contains(said), "{image}: {}", run.log);
        }
        assert!(
            run.steps[1].log.contains("step [--verbose]"),
            "{image}: {}",
            run.log
        );
    }
    docker(&["image", "rm", "-f", &own], "");
}
