//! card_600f3ff95612: a job in an image that has an `ENTRYPOINT` of its own, and in one
//! that has no shell.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use crate::docker_job::{
    job_user, missing_shell_notice, prepare, start_steps_container, JobContainer, JobLimits,
};

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "docker {args:?}: {error}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// An image that goes with the test.
struct Image(String);

impl Image {
    fn build(name: &str, dockerfile: &str) -> Self {
        let context = tempfile::tempdir().unwrap();
        std::fs::write(context.path().join("Dockerfile"), dockerfile).unwrap();
        let tag = format!("plombir-entrypoint-test:{name}-{}", std::process::id());
        docker(&["build", "-q", "-t", &tag, context.path().to_str().unwrap()]);
        Self(tag)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _removed = Command::new("docker").args(["rmi", &self.0]).output();
    }
}

fn job<'a>(
    name: &'a str,
    image: &'a Image,
    script: &'a str,
    root: &'a Path,
    limits: &'a JobLimits,
    user: Option<String>,
) -> JobContainer<'a> {
    JobContainer {
        name,
        image: &image.0,
        script,
        workspace: root,
        user,
        variables: &[],
        limits,
        temp: Some(root),
        actions: None,
        network: None,
        tool_cache: None,
        proxy: None,
        home: Default::default(),
    }
}

/// The exit code and the output of a job of one script.
async fn run_script(job: &JobContainer<'_>) -> (i32, String) {
    let mut prepared = prepare("docker", job).await.unwrap();
    let output = prepared.command.output().await.unwrap();
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code().unwrap(), log)
}

#[tokio::test]
#[ignore = "needs a Docker daemon that builds images and the alpine:3.20 image"]
async fn a_job_runs_in_an_image_with_an_entrypoint() {
    let image = Image::build(
        "own",
        "FROM alpine:3.20\nENV OF_THE_IMAGE=kept\nENV PATH=/opt/tool:/usr/bin:/bin\nUSER 1234\n\
         WORKDIR /srv\nENTRYPOINT [\"/bin/echo\", \"the entrypoint ran\"]\nCMD [\"of the image\"]\n",
    );
    let root = tempfile::tempdir().unwrap();
    let limits = JobLimits::default();
    let name = format!("plombir-git-entrypoint-{}", std::process::id());
    let script = "echo \"<$(id -u)|$(pwd)|$OF_THE_IMAGE|$PATH>\"";
    let (of_the_job, _) = job_user(OsStr::new("docker")).await;
    let uid = of_the_job.as_deref().map(|user| user.split(':').next());
    let uid = uid.flatten().unwrap_or("1234").to_string();
    // The user is the job's, and the image's where the runner names none.
    for (user, uid) in [(of_the_job.clone(), uid.as_str()), (None, "1234")] {
        let job = job(&name, &image, script, root.path(), &limits, user);
        let (code, log) = run_script(&job).await;
        assert_eq!(code, 0, "{log}");
        let expected = format!("<{uid}|/workspace|kept|/opt/tool:/usr/bin:/bin>\n");
        assert_eq!(log, expected);
    }

    let job = job(&name, &image, "", root.path(), &limits, of_the_job);
    let started = start_steps_container("docker", &job).await;
    let step = Command::new("docker")
        .args(["exec", &name, "sh", "-c", script])
        .output();
    let _removed = Command::new("docker").args(["rm", "-f", &name]).output();
    let started = started.unwrap_or_else(|failed| panic!("{}", failed.log));
    assert_eq!(started.path, "/opt/tool:/usr/bin:/bin");
    assert_eq!(
        String::from_utf8_lossy(&step.unwrap().stdout),
        format!("<{uid}|/workspace|kept|/opt/tool:/usr/bin:/bin>\n")
    );
}

#[tokio::test]
#[ignore = "needs a Docker daemon that builds images"]
async fn an_image_without_a_shell_is_refused_in_words() {
    let image = Image::build("bare", "FROM scratch\nCOPY Dockerfile /file\n");
    let root = tempfile::tempdir().unwrap();
    let limits = JobLimits::default();
    let name = format!("plombir-git-no-shell-{}", std::process::id());
    let job = job(&name, &image, "echo ran", root.path(), &limits, None);

    let (code, log) = run_script(&job).await;
    let notice = missing_shell_notice(code, &log);
    let notice = notice.unwrap_or_else(|| panic!("{code}: {log}"));
    assert!(notice.contains("no `sh`"), "{notice}");

    let started = start_steps_container("docker", &job).await;
    let _removed = Command::new("docker").args(["rm", "-f", &name]).output();
    let failed = started.err().expect("nothing runs in it");
    assert_ne!(failed.exit_code, 0, "{}", failed.log);
    assert!(
        failed.log.contains("the image needs `sh`"),
        "{}",
        failed.log
    );
}
