//! What a job of steps gives its container, seen by a stand-in for `docker` and by
//! a real one.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use crate::ci_steps::{run_job_steps, JobRun, JobSupport, Silent, StepSpec, StepsImage};

/// Keeps its one container as a file and writes down what it is asked.
const DOCKER: &str = r##"#!/bin/sh
state="$(dirname "$0")"
id=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210
case "$1" in
info)
    echo '["name=seccomp,profile=builtin"]' ;;
image)
    echo sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ;;
create)
    echo "$*" > "$state/create"
    env > "$state/create-environment"
    : > "$state/container"
    echo "$id" ;;
exec)
    case "$*" in
    *'printf %s "$PATH"') printf /bin ;;
    *) echo "$*" | head -n 1 >> "$state/steps" ;;
    esac ;;
rm)
    rm -f "$state/container" ;;
esac
exit 0
"##;

struct Docker {
    root: tempfile::TempDir,
}

impl Docker {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("workspace")).unwrap();
        let docker = Self { root };
        std::fs::write(docker.program(), DOCKER).unwrap();
        std::fs::set_permissions(docker.program(), std::fs::Permissions::from_mode(0o755)).unwrap();
        docker
    }

    fn program(&self) -> PathBuf {
        self.root.path().join("docker")
    }

    fn wrote(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.path().join(file)).unwrap()
    }

    async fn run(&self, steps: &[StepSpec], secrets: Option<&BTreeSet<String>>) -> JobRun {
        let workspace = self.root.path().join("workspace");
        run_in(self.program().as_os_str(), &workspace, steps, secrets).await
    }
}

/// Runs a job that is given the secret `ALPHA` and the variable `REGION`.
async fn run_in(
    program: &OsStr,
    workspace: &std::path::Path,
    steps: &[StepSpec],
    secrets: Option<&BTreeSet<String>>,
) -> JobRun {
    let env = [("REGION", "north"), ("ALPHA", "alpha-value")]
        .map(|(name, value)| (name.to_string(), value.to_string()));
    let limits = crate::docker_job::JobLimits::default();
    run_job_steps(
        steps,
        &env,
        workspace,
        Some(StepsImage {
            program,
            name: &format!("plombir-git-container-test-{}", std::process::id()),
            image: "alpine:3.20",
            limits: &limits,
        }),
        None,
        &crate::log_mask::LogMask::new(&[]),
        &BTreeMap::new(),
        &BTreeMap::new(),
        secrets,
        JobSupport::default(),
        &mut Silent,
    )
    .await
}

fn step(name: &str, run: &str, secrets: &[&str]) -> StepSpec {
    StepSpec {
        name: name.into(),
        id: None,
        run: run.into(),
        shell: Some("sh".into()),
        working_directory: None,
        env: BTreeMap::new(),
        continue_on_error: false,
        timeout_minutes: None,
        condition: None,
        secrets: secrets.iter().map(|name| name.to_string()).collect(),
        action: None,
        reads_env: None,
    }
}

#[tokio::test]
async fn the_container_gets_what_every_step_gets_and_a_step_its_own_secrets() {
    let docker = Docker::new();
    let secrets = BTreeSet::from(["ALPHA".to_string()]);
    let steps = [
        step("Names it", "true", &["ALPHA"]),
        step("Does not", "true", &[]),
    ];
    let result = docker.run(&steps, Some(&secrets)).await;
    assert_eq!(result.exit_code, 0, "{}", result.log);

    let create = docker.wrote("create");
    assert!(create.contains(" -e REGION "), "{create}");
    assert!(!create.contains("ALPHA"), "{create}");
    let environment = docker.wrote("create-environment");
    assert!(environment.contains("REGION=north"), "{environment}");
    assert!(!environment.contains("alpha-value"), "{environment}");

    let ran = docker.wrote("steps");
    let given: Vec<bool> = ran.lines().map(|line| line.contains(" -e ALPHA ")).collect();
    assert_eq!(given, [true, false], "{ran}");
}

/// Of such a job nobody knows which of its variables are secrets.
#[tokio::test]
async fn a_job_without_a_secret_list_gives_its_container_every_variable() {
    let docker = Docker::new();
    let result = docker.run(&[step("Any", "true", &[])], None).await;
    assert_eq!(result.exit_code, 0, "{}", result.log);
    let create = docker.wrote("create");
    assert!(create.contains(" -e REGION "), "{create}");
    assert!(create.contains(" -e ALPHA "), "{create}");
}

#[tokio::test]
#[ignore = "needs a Docker daemon and the alpine:3.20 image"]
async fn a_step_in_a_real_container_reads_the_secrets_it_names() {
    let root = tempfile::tempdir().unwrap();
    let secrets = BTreeSet::from(["ALPHA".to_string()]);
    let print = "printenv\ntr '\\0' '\\n' < /proc/1/environ | sed 's/^/first: /'";
    let result = run_in(
        OsStr::new("docker"),
        root.path(),
        &[
            step("Names it", "echo \"given $ALPHA\"", &["ALPHA"]),
            step("Does not", print, &[]),
        ],
        Some(&secrets),
    )
    .await;
    assert_eq!(result.exit_code, 0, "{}", result.log);
    assert!(result.log.contains("given alpha-value"), "{}", result.log);
    assert!(
        result.log.contains("first: REGION=north"),
        "{}",
        result.log
    );
    assert_eq!(
        result.log.matches("alpha-value").count(),
        1,
        "{}",
        result.log
    );
}
