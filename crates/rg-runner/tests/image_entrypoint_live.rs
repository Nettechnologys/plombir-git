//! card_600f3ff95612: what this runner's job says in an image with an `ENTRYPOINT` of its
//! own, and in one without a shell. What the container is made of is tested in
//! `rg-process`, for both runners.
//!
//! `#[ignore]`d like the other Docker tests: run with `--ignored` where a daemon is.

use std::process::Command;

/// Run `echo ran` in an image of `dockerfile`: the exit code and the log.
async fn run_in(name: &str, dockerfile: &str) -> (i32, String) {
    let context = tempfile::tempdir().unwrap();
    std::fs::write(context.path().join("Dockerfile"), dockerfile).unwrap();
    let name = format!("plombir-git-image-{name}-{}", std::process::id());
    let built = Command::new("docker")
        .args(["build", "-q", "-t", &name])
        .arg(context.path())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "{error}");
    let workspace = tempfile::tempdir().unwrap();
    let outcome = rg_runner::run_job_docker(
        &name,
        "echo ran",
        &[],
        workspace.path(),
        &name,
        &rg_runner::JobLimits::default(),
        rg_process::live_log::LiveOutput::channel().0,
        None,
        Default::default(),
    )
    .await;
    let _removed = Command::new("docker").args(["rmi", &name]).output();
    outcome
}

#[tokio::test]
#[ignore = "needs a Docker daemon that builds images and the alpine:3.20 image"]
async fn the_script_runs_and_not_the_entrypoint_of_the_image() {
    let own = "FROM alpine:3.20\nENTRYPOINT [\"/bin/echo\", \"the entrypoint\"]\n";
    assert_eq!(run_in("own", own).await, (0, "ran\n".to_string()));

    let (code, log) = run_in("bare", "FROM scratch\nCOPY Dockerfile /file\n").await;
    assert_eq!(code, 127, "{log}");
    assert!(
        log.contains("[plombir-git-runner] The job did not start: its image has no `sh`"),
        "{log}"
    );
}
