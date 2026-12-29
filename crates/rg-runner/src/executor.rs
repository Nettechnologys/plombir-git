//! Local and Docker job execution, cache-key resolution, and variable assembly.

use anyhow::Result;

use crate::api::PollJobResponse;

pub(crate) fn resolved_cache(
    job: &PollJobResponse,
    variables: &[(String, String)],
) -> Result<Option<(String, Vec<String>)>> {
    let (Some(template), Some(paths)) = (&job.cache_key, &job.cache_paths) else {
        return Ok(None);
    };
    cache_of(template, paths, variables).map(Some)
}

/// The cache `template` names with the job's `variables`, and the paths kept
/// under it.
pub(crate) fn cache_of(
    template: &str,
    paths: &[String],
    variables: &[(String, String)],
) -> Result<(String, Vec<String>)> {
    let key = rg_process::cache_key::fill_cache_key(template, variables);
    rg_process::kept_files::check_cache(&key, paths).map_err(anyhow::Error::msg)?;
    Ok((key, paths.to_vec()))
}

/// The artifact this job publishes, checked against what the server will
/// accept before the archive is packed.
///
/// Mirrors [`resolved_cache`]: the server validated the same rules when the
/// pipeline was created, and this runner re-states them because it is the party
/// that walks the workspace — a path that escapes it would pack files the job
/// was never given.
pub(crate) fn resolved_artifacts(job: &PollJobResponse) -> Result<Option<(String, Vec<String>)>> {
    let (Some(name), Some(paths)) = (&job.artifact_name, &job.artifact_paths) else {
        return Ok(None);
    };
    artifact_of(name, paths).map(Some)
}

/// [`resolved_artifacts`] of a native artifact on its own.
pub(crate) fn artifact_of(name: &str, paths: &[String]) -> Result<(String, Vec<String>)> {
    rg_process::kept_files::check_artifact(name, paths).map_err(anyhow::Error::msg)?;
    Ok((name.to_owned(), paths.to_vec()))
}

/// [`resolved_artifacts`] of an Actions artifact on its own (GitHub name rules).
pub(crate) fn actions_artifact_of(name: &str, paths: &[String]) -> Result<(String, Vec<String>)> {
    rg_process::kept_files::check_actions_artifact(name, paths).map_err(anyhow::Error::msg)?;
    Ok((name.to_owned(), paths.to_vec()))
}

pub(crate) enum PackOutcome {
    Packed,
    NoFiles(String),
}

/// Pack the declared paths, resolved inside `workspace`, into a `tar` at
/// `archive`, writing the common-directory PAX header first.
pub(crate) fn pack_artifact_with_options(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &rg_process::packing::Stop,
    include_hidden_files: bool,
) -> Result<PackOutcome> {
    use anyhow::Context;

    let file = std::fs::File::create(archive).with_context(|| {
        format!(
            "failed to create the artifact archive `{}`",
            archive.display()
        )
    })?;
    let file = rg_process::archive_limit::Limited::new(file, most);
    let mut builder = rg_process::workspace_archive::WorkspaceArchive::new(workspace, file)?
        .stopped_by(stop)
        .include_hidden_files(include_hidden_files)
        .of_an_artifact(paths)?;
    let kept = builder
        .append_declared(paths)
        .context("failed to pack the declared paths")?;
    builder
        .finish()
        .context("failed to finalize the artifact archive")?;
    if let Some(why) = kept.is_no_artifact(paths) {
        return Ok(PackOutcome::NoFiles(why));
    }
    Ok(PackOutcome::Packed)
}

/// Typed empty-match outcome so callers can separate "no files matched"
/// (default `if-no-files-found: warn`) from real I/O or HTTP errors (M6).
#[derive(Debug)]
pub(crate) struct NoArtifactFiles(pub(crate) String);

impl std::fmt::Display for NoArtifactFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoArtifactFiles {}

/// Pack the declared paths, resolved inside `workspace`, into a `tar` at
/// `archive`.
///
/// A declaration that matched no file at all fails instead of producing an
/// empty archive: publishing one would show an artifact on the pipeline whose
/// emptiness is only discovered by whoever unpacks it. The writing stops at
/// `most` bytes ([`rg_process::archive_limit`]).
#[cfg(test)]
pub(crate) fn pack_artifact(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &rg_process::packing::Stop,
) -> Result<()> {
    pack_artifact_with_hidden(workspace, paths, archive, most, stop, true)
}

pub(crate) fn pack_artifact_with_hidden(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &rg_process::packing::Stop,
    include_hidden_files: bool,
) -> Result<()> {
    match pack_artifact_with_options(workspace, paths, archive, most, stop, include_hidden_files)? {
        PackOutcome::Packed => Ok(()),
        PackOutcome::NoFiles(why) => Err(NoArtifactFiles(why).into()),
    }
}

/// Execute a job script locally via platform-appropriate shell.
pub(crate) async fn run_job_local(
    script: &str,
    variables: &[(String, String)],
    workspace: &std::path::Path,
    live: rg_process::live_log::LiveOutput,
) -> (i32, String) {
    // Which of them are secrets the server knows.
    let uncut = rg_process::log_cut::Uncut::of_variables(variables);
    #[cfg(unix)]
    let output = {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .current_dir(workspace)
            .env_clear();
        for (key, value) in variables {
            command.env(key, value);
        }
        rg_process::output_ci_job_in_process_tree_live(&mut command, live, uncut).await
    };

    #[cfg(windows)]
    let output = {
        let mut command = tokio::process::Command::new("powershell.exe");
        command
            .args(&["-NoProfile", "-NonInteractive", "-Command", script])
            .current_dir(workspace)
            .env_clear();
        for (key, value) in variables {
            command.env(key, value);
        }
        rg_process::output_ci_job_in_process_tree_live(&mut command, live, uncut).await
    };

    match output {
        Ok(o) => (o.status.code().unwrap_or(-1), o.log()),
        Err(e) => (-1, format!("Failed to spawn job: {}", e)),
    }
}

/// Name of the Docker container a job runs in.
///
/// Written down once because three places have to agree on it: this executor,
/// which starts the container; the job-timeout branch, which kills a container
/// that outran its deadline; and the stop path, which removes the container of a
/// job interrupted mid-flight. The last two spelt the name out inline.
pub(crate) fn job_container_name(job_id: i64) -> String {
    format!(
        "{JOB_CONTAINER_PREFIX}{job_id}-{}",
        uuid::Uuid::new_v4().simple()
    )
}

const JOB_CONTAINER_PREFIX: &str = "plombir-git-runner-job-";

/// Whether `name` is one [`job_container_name`] gives.
pub(crate) fn is_job_container_name(name: &str) -> bool {
    name.strip_prefix(JOB_CONTAINER_PREFIX)
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(job_id, nonce)| {
            job_id
                .parse::<i64>()
                .is_ok_and(|parsed| parsed.to_string() == job_id)
                && uuid::Uuid::try_parse(nonce)
                    .is_ok_and(|parsed| parsed.simple().to_string() == nonce)
        })
}

/// Execute a job script inside a Docker container — behind the egress proxy
/// of [`rg_process::egress`] when the job is an agent run's (`egress`).
#[allow(clippy::too_many_arguments)]
pub async fn run_job_docker(
    image: &str,
    script: &str,
    variables: &[(String, String)],
    workspace: &std::path::Path,
    container_name: &str,
    limits: &rg_process::docker_job::JobLimits,
    live: rg_process::live_log::LiveOutput,
    egress: Option<&rg_process::egress::EgressPolicy>,
    home: rg_process::docker_job::ContainerHome,
) -> (i32, String) {
    // Check if Docker daemon is running
    let docker_ok = rg_process::docker_job::client("docker")
        .arg("info")
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);

    if !docker_ok {
        let msg = docker_unavailable_message(image);
        tracing::warn!("{}", msg);
        return (-1, msg);
    }

    // Who the job runs as depends on the daemon: on a rootless one this
    // process's uid is not the workspace's owner inside the container.
    let (user, user_notice) = rg_process::docker_job::job_user("docker".as_ref()).await;

    // An agent run's job sits alone on an internal network with its egress
    // proxy, which connects only to the run's allowlist (ADR-0001 D8). The
    // proxy not starting fails the job; it never runs on an open network.
    let egress = match egress {
        Some(policy) => {
            match rg_process::egress::start("docker".as_ref(), container_name, policy).await {
                Ok(started) => Some(started),
                Err(failed) => return (1, failed.log),
            }
        }
        None => None,
    };
    let network = egress
        .as_ref()
        .map(rg_process::egress::StartedEgress::network);
    let proxy = egress.as_ref().map(|_| rg_process::egress::proxy_url());
    let (code, log) = run_container(
        image,
        script,
        variables,
        workspace,
        container_name,
        limits,
        live,
        user,
        user_notice,
        network.as_deref(),
        proxy.as_deref(),
        home,
    )
    .await;
    let Some(started) = egress else {
        return (code, log);
    };
    let stopped = started.stopped().await;
    started.stop().await;
    match stopped {
        Some(stopped) => (
            if code == 0 { 1 } else { code },
            format!("{log}\n{stopped}"),
        ),
        None => (code, log),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_container(
    image: &str,
    script: &str,
    variables: &[(String, String)],
    workspace: &std::path::Path,
    container_name: &str,
    limits: &rg_process::docker_job::JobLimits,
    live: rg_process::live_log::LiveOutput,
    user: Option<String>,
    user_notice: Option<String>,
    network: Option<&str>,
    proxy: Option<&str>,
    home: rg_process::docker_job::ContainerHome,
) -> (i32, String) {
    // The image is found or pulled with the operator's credentials, then
    // the container is created from its ID with the job's variables; see
    // `rg_process::docker_job`.
    let prepared = match rg_process::docker_job::prepare(
        "docker",
        &rg_process::docker_job::JobContainer {
            name: container_name,
            image,
            script,
            workspace,
            user,
            variables,
            limits,
            temp: None,
            actions: None,
            network,
            tool_cache: None,
            proxy,
            home,
        },
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(rg_process::docker_job::PrepareFailed::Refused(refused)) => {
            return (-1, refused.to_string())
        }
        Err(rg_process::docker_job::PrepareFailed::ImageUnavailable(unavailable)) => {
            return (unavailable.exit_code, unavailable.log)
        }
        Err(rg_process::docker_job::PrepareFailed::NotStarted(not_started)) => {
            return (not_started.exit_code, not_started.log)
        }
    };

    let mut command = prepared.command;
    let uncut = rg_process::log_cut::Uncut::of_variables(variables);
    match rg_process::output_ci_job_in_process_tree_live(&mut command, live, uncut).await {
        Ok(o) => {
            let code = o.status.code().unwrap_or(-1);
            let mut log = o.log();
            if code != 0 && log.is_empty() {
                log = format!("Docker exited with code {}", code);
            }
            if let Some(notice) = rg_process::docker_job::missing_shell_notice(code, &log) {
                log = format!("{}\n[plombir-git-runner] {notice}\n", log.trim_end());
            }
            if !prepared.pull_log.is_empty() {
                log = format!("{}\n{log}", prepared.pull_log.trim_end());
            }
            if let Some(notice) = user_notice {
                log = format!("[plombir-git-runner] {notice}\n{log}");
            }
            if let Some(notice) = rg_process::docker_job::left_out_variables_notice(variables) {
                if !log.is_empty() && !log.ends_with('\n') {
                    log.push('\n');
                }
                log.push_str("[plombir-git-runner] ");
                log.push_str(&notice);
                log.push('\n');
            }
            (code, log)
        }
        Err(e) => (-1, format!("Failed to run docker: {}", e)),
    }
}

fn docker_unavailable_message(image: &str) -> String {
    format!(
        "Docker daemon not available. Job requires image '{}' but cannot run in container. \
         Refusing to fall back to local execution.",
        image
    )
}

pub(crate) fn job_variables(value: Option<&serde_json::Value>) -> Vec<(String, String)> {
    let mut variables = value
        .and_then(serde_json::Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(key, value)| {
                    let value = match value {
                        serde_json::Value::String(value) => value.clone(),
                        serde_json::Value::Number(value) => value.to_string(),
                        serde_json::Value::Bool(value) => value.to_string(),
                        _ => return None,
                    };
                    Some((key.clone(), value))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Ok(path) = std::env::var("PATH") {
        variables.push(("PATH".into(), path));
    }
    if let Ok(lang) = std::env::var("LANG") {
        variables.push(("LANG".into(), lang));
    }
    variables
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The argv of one job container, built the way `run_job_docker` builds it.
    fn job_args(
        image: &str,
        script: &str,
        variables: &[(String, String)],
        workspace: &std::path::Path,
        name: &str,
    ) -> Vec<String> {
        rg_process::docker_job::run_args(
            &rg_process::docker_job::JobContainer {
                name,
                image,
                script,
                workspace,
                user: rg_process::container_user(),
                variables,
                limits: &rg_process::docker_job::JobLimits::default(),
                temp: None,
                actions: None,
                network: None,
                tool_cache: None,
                proxy: None,
                home: Default::default(),
            },
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .expect("test workspace is UTF-8")
    }

    #[test]
    fn same_job_id_gets_distinct_container_names_for_independent_runs() {
        let first = job_container_name(7);
        let second = job_container_name(7);
        assert_ne!(first, second);
        assert!(first.starts_with("plombir-git-runner-job-7-"));
        assert!(second.starts_with("plombir-git-runner-job-7-"));

        for name in [&first, &second] {
            let args = job_args("alpine:3.20", "true", &[], std::path::Path::new("."), name);
            assert!(args.windows(2).any(|pair| pair == ["--name", name]));
        }
    }

    #[test]
    fn docker_unavailable_message_is_fail_closed() {
        let msg = docker_unavailable_message("alpine:3.20");

        assert!(msg.contains("alpine:3.20"));
        assert!(msg.contains("Refusing to fall back to local execution"));
    }

    #[test]
    fn job_container_applies_sandbox_hardening() {
        let variables = vec![("CI_JOB_TOKEN".to_string(), "secret".to_string())];
        let args = job_args(
            "alpine:3.20",
            "echo hi",
            &variables,
            std::path::Path::new("/workspace/repo"),
            "plombir-git-runner-job-7",
        );

        // Defense-in-depth flags aligned with rg-ci PipelineRunner.
        let window =
            |flag: &str, value: &str| args.windows(2).any(|w| w[0] == flag && w[1] == value);
        assert!(
            window("--cap-drop", "ALL"),
            "missing --cap-drop=ALL: {args:?}"
        );
        assert!(
            window("--security-opt", "no-new-privileges"),
            "missing no-new-privileges: {args:?}"
        );
        // An init reaps the zombies a job's orphaned grandchildren leave.
        let options = &args[..args.iter().position(|a| a == "--").unwrap()];
        assert!(
            options.iter().any(|a| a == "--init"),
            "missing --init: {args:?}"
        );
        assert!(
            window(
                "--pids-limit",
                &rg_process::docker_job::PIDS_LIMIT.to_string()
            ),
            "missing --pids-limit"
        );
        assert!(
            window("--memory", rg_process::docker_job::MEMORY_LIMIT),
            "missing --memory"
        );
        assert!(
            window("--cpus", rg_process::docker_job::CPU_LIMIT),
            "missing --cpus"
        );

        // Never grant a path to the host daemon / devices.
        assert!(
            !args.iter().any(|a| a == "--privileged"),
            "--privileged leaked in"
        );
        assert!(
            !args.iter().any(|a| a.contains("docker.sock")),
            "docker socket mounted"
        );

        // Secret values must not appear on the command line — only the name.
        assert!(args.iter().any(|a| a == "CI_JOB_TOKEN"));
        assert!(
            !args.iter().any(|a| a == "secret"),
            "secret value leaked into argv"
        );

        // The entrypoint, image's ID and the script still terminate the invocation, and
        // the client that carries the job's variables cannot pull.
        assert_eq!(
            &args[args.len() - 6..],
            &[
                "--entrypoint",
                "sh",
                "--",
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "-c",
                "echo hi"
            ]
        );
        assert!(window("--pull", "never"), "missing --pull never: {args:?}");
    }

    /// Container root has no `CAP_DAC_OVERRIDE` under `--cap-drop ALL`, so an
    /// owner-only workspace is unreadable to it, and whatever it does create is
    /// root-owned and outlives the runner's cleanup.
    #[cfg(unix)]
    #[test]
    fn docker_jobs_run_as_the_owner_of_their_workspace_with_a_home_inside_the_container() {
        let variables = vec![
            (
                "HOME".to_string(),
                "/tmp/plombir-git-runner/jobs/7".to_string(),
            ),
            ("CI".to_string(), "true".to_string()),
        ];
        let args = job_args(
            "node:20",
            "npm ci",
            &variables,
            std::path::Path::new("/tmp/plombir-git-runner/jobs/7"),
            "plombir-git-runner-job-7",
        );

        let owner = rg_process::container_user().expect("a unix process has a uid");
        let window =
            |flag: &str, value: &str| args.windows(2).any(|w| w[0] == flag && w[1] == value);
        assert!(window("--user", &owner), "missing --user {owner}: {args:?}");
        assert!(
            window("-e", "HOME=/tmp"),
            "missing container HOME: {args:?}"
        );
        assert!(
            !window("-e", "HOME"),
            "the host workspace path was passed as the container's HOME: {args:?}"
        );
        assert!(window("-e", "CI"));
    }

    #[tokio::test]
    async fn local_executor_injects_polled_variables_with_a_clean_environment() {
        let variables = vec![("RUNNER_MESSAGE".into(), "hello".into())];
        let (code, log) = run_job_local(
            "test \"$RUNNER_MESSAGE\" = hello && test -z \"$PLOMBIR_GIT_HOST_SECRET\" && echo ok",
            &variables,
            std::path::Path::new("."),
            rg_process::live_log::LiveOutput::channel().0,
        )
        .await;
        assert_eq!(code, 0, "{log}");
        assert!(log.contains("ok"));
    }

    /// W18L-R6: the server masks the log with the secrets among the variables, and
    /// finds one only whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_cut_in_the_log_goes_through_a_variable() {
        let secret: String = (0..400).map(|n| format!("{n:x}/")).collect();
        let (code, log) = run_job_local(
            "yes \"$KEY\" | head -n 1500",
            &[("KEY".into(), secret.clone())],
            std::path::Path::new("."),
            rg_process::live_log::LiveOutput::channel().0,
        )
        .await;
        assert_eq!(code, 0);
        assert!(log.contains(" omitted here"));
        let masked = log.replace(&secret, "***");
        let line = masked
            .lines()
            .find(|line| !line.is_empty() && *line != "***" && !line.contains(" omitted here"));
        assert_eq!(line, None);
    }

    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    async fn assert_process_stops(pid: u32, description: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_is_alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "{description} process {pid} survived the job timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn recorded_pid(path: &std::path::Path) -> u32 {
        std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("fixture did not record {}: {error}", path.display()))
            .trim()
            .parse()
            .unwrap_or_else(|error| {
                panic!("fixture recorded an invalid {}: {error}", path.display())
            })
    }

    #[cfg(unix)]
    struct RecordedPidCleanup(Vec<std::path::PathBuf>);

    #[cfg(unix)]
    impl Drop for RecordedPidCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let Ok(pid) = std::fs::read_to_string(path) else {
                    continue;
                };
                drop(
                    std::process::Command::new("kill")
                        .args(["-KILL", pid.trim()])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status(),
                );
            }
        }
    }

    /// The polled runner's production local executor is canceled by the outer
    /// deadline in `run_jobs_until_shutdown`. Dropping that future must stop the
    /// direct shell and work it already forked, not merely return a timeout row.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_executor_cancellation_kills_the_shell_and_its_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let shell_pid_file = temp.path().join("runner-shell.pid");
        let child_pid_file = temp.path().join("runner-child.pid");
        let _pid_cleanup = RecordedPidCleanup(vec![shell_pid_file.clone(), child_pid_file.clone()]);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{}'; sleep 30 & child=$!; \
             printf '%s\\n' \"$child\" > '{}'; wait \"$child\"",
            shell_pid_file.display(),
            child_pid_file.display()
        );

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run_job_local(
                &script,
                &job_variables(None),
                temp.path(),
                rg_process::live_log::LiveOutput::channel().0,
            ),
        )
        .await;
        assert!(
            result.is_err(),
            "fixture unexpectedly finished before timeout"
        );

        assert_process_stops(recorded_pid(&shell_pid_file), "external runner shell").await;
        assert_process_stops(
            recorded_pid(&child_pid_file),
            "external runner shell descendant",
        )
        .await;
    }

    /// The other half of the wire contract `rg-http`'s
    /// `a_runner_publishes_the_artifact_its_job_declared` asserts on the server
    /// side: this runner reads exactly the two field names the poll body
    /// carries. Deserialized from a body rather than built as a struct — a
    /// renamed field would still compile as a struct literal and would still
    /// arrive as `None` from a real server.
    #[test]
    fn a_polled_job_carries_the_artifact_its_workflow_declared() {
        let body = r#"{
            "job_id": 7,
            "name": "build",
            "script": ["echo ok"],
            "image": null,
            "variables": null,
            "cache_key": null,
            "cache_paths": null,
            "artifact_name": "build-report",
            "artifact_paths": ["out/report.txt"],
            "timeout": 60
        }"#;
        let job: PollJobResponse =
            serde_json::from_str(body).expect("a poll body this runner is handed");
        let (name, paths) = resolved_artifacts(&job)
            .expect("a declaration the server validated is one this runner accepts")
            .expect("a job that declares an artifact must resolve to one");
        assert_eq!(name, "build-report");
        assert_eq!(paths, vec!["out/report.txt".to_string()]);
        // An older server says nothing of a limit, and takes a gigabyte.
        assert_eq!(job.archive_most(), Some(1024 * 1024 * 1024));
        for (said, most) in [("null", None), ("65536", Some(65536))] {
            let body = body.replacen('{', &format!(r#"{{ "archive_max_bytes": {said},"#), 1);
            let job: PollJobResponse = serde_json::from_str(&body).unwrap();
            assert_eq!(job.archive_most(), most, "{said}");
        }

        let escaping = PollJobResponse {
            artifact_paths: Some(vec!["../outside".into()]),
            ..job
        };
        assert!(
            resolved_artifacts(&escaping).is_err(),
            "a path that leaves the workspace would pack files this job was never given"
        );
    }

    /// Packing is what turns declared paths into the archive the server stores,
    /// and a declaration that matched nothing has to fail rather than produce
    /// an empty archive somebody downloads before finding out.
    #[test]
    fn packing_carries_the_declared_paths_and_refuses_an_empty_match() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join("out")).unwrap();
        std::fs::write(workspace.path().join("out/report.txt"), b"artifact-bytes").unwrap();
        let archive = workspace.path().join("packed.tar");

        let declared = ["out/report.txt".to_string()];
        pack_artifact(
            workspace.path(),
            &declared,
            &archive,
            None,
            &Default::default(),
        )
        .expect("a declared path that exists must pack");
        let mut unpacked = tar::Archive::new(std::fs::File::open(&archive).unwrap());
        let entries: Vec<String> = unpacked
            .entries()
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                if entry.header().entry_type().is_pax_global_extensions() {
                    return None;
                }
                Some(entry.path().unwrap().display().to_string())
            })
            .collect();
        assert_eq!(entries, vec!["out/report.txt".to_string()]);

        let error = pack_artifact(
            workspace.path(),
            &["out/never-built.txt".to_string()],
            &workspace.path().join("empty.tar"),
            None,
            &Default::default(),
        )
        .expect_err("an archive with nothing in it must not pass for a published artifact");
        assert!(
            format!("{error:#}").contains("none of the declared artifact paths exist"),
            "{error:#}"
        );
    }

    /// The runner host packs what a container left in the workspace, and the
    /// host can read its own `runner.toml`. A symlink out of the workspace —
    /// relative as committed, absolute as a job creates it — must reach the
    /// artifact as a link or as a refusal, never as the target's bytes
    /// (card_79b1c2a906ec).
    #[cfg(unix)]
    #[test]
    fn packing_an_artifact_never_follows_a_symlink_out_of_the_workspace() {
        use std::os::unix::fs::symlink;
        const SECRET: &[u8] = b"runner-host-token-secret";

        let root = tempfile::tempdir().unwrap();
        // Archives land outside the tree under test: one written inside a
        // directory a followed link walks would grow by reading itself.
        let output = tempfile::tempdir().unwrap();
        let workspace = root.path().join("job-7");
        std::fs::create_dir_all(workspace.join("out")).unwrap();
        std::fs::write(root.path().join("runner.toml"), SECRET).unwrap();
        symlink("../../runner.toml", workspace.join("out/relative")).unwrap();
        symlink(
            root.path().join("runner.toml"),
            workspace.join("out/absolute"),
        )
        .unwrap();
        symlink("../runner.toml", workspace.join("leak-relative")).unwrap();
        symlink(
            root.path().join("runner.toml"),
            workspace.join("leak-absolute"),
        )
        .unwrap();
        let carries_secret = |archive: &std::path::Path| {
            let bytes = std::fs::read(archive).unwrap();
            bytes.windows(SECRET.len()).any(|window| window == SECRET)
        };

        let archive = output.path().join("out.tar");
        pack_artifact(
            &workspace,
            &["out".to_string()],
            &archive,
            None,
            &Default::default(),
        )
        .expect("out must pack");
        assert!(
            !carries_secret(&archive),
            "the artifact carries a file a symlink inside `out` points at"
        );

        for declared in ["leak-relative", "leak-absolute"] {
            let archive = output.path().join(format!("{declared}.tar"));
            let error = pack_artifact(
                &workspace,
                &[declared.to_string()],
                &archive,
                None,
                &Default::default(),
            )
            .expect_err("a declared symlink out of the workspace must be refused");
            assert!(
                format!("{error:#}").contains("leaves the CI workspace"),
                "{declared}: {error:#}"
            );
            assert!(
                !archive.exists() || !carries_secret(&archive),
                "the artifact for `{declared}` carries the target's bytes"
            );
        }
    }

    #[test]
    fn resolves_cache_key_from_polled_environment_and_rejects_escape() {
        let job = PollJobResponse {
            job_id: 1,
            attempt: None,
            name: "cache".into(),
            script: vec![],
            image: None,
            tags: None,
            variables: None,
            cache_key: Some("build-${CI_SHA}".into()),
            cache_paths: Some(vec!["target".into()]),
            artifact_name: None,
            artifact_paths: None,
            timeout: 60,
            steps: None,
            needs: Default::default(),
            outputs: Default::default(),
            services: Vec::new(),
            secrets: None,
            egress: None,
            actions: Vec::new(),
            tool_cache_ref: None,
            repository_id: None,
            tool_cache_default_ref: None,
            archive_max_bytes: None,
            event: None,
        };
        let cache = resolved_cache(&job, &[("CI_SHA".into(), "abc".into())])
            .unwrap()
            .unwrap();
        assert_eq!(cache.0, "build-abc");
        let invalid = PollJobResponse {
            cache_paths: Some(vec!["../outside".into()]),
            ..job
        };
        assert!(resolved_cache(&invalid, &[]).is_err());
    }

    /// card_787f94d4f679: the key this runner makes of a template is the one
    /// the embedded runner makes (`rg_ci::runner`, the test of this name).
    #[test]
    fn a_cache_key_names_whole_variables() {
        let env = [
            ("CI", "true"),
            ("CI_COMMIT_SHA", "abc123"),
            ("DEPS", "of-$CI-${CI}"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        for (template, expected) in [
            ("deps-$CI_COMMIT_SHA", "deps-abc123"),
            ("deps-${CI_COMMIT_SHA}", "deps-abc123"),
            ("$CI/$CI_COMMIT_SHA-$CI", "true/abc123-true"),
            ("$DEPS", "of-$CI-${CI}"),
            ("${DEPS}", "of-$CI-${CI}"),
            ("$CI_COMMIT/${CI_COMMIT}", "$CI_COMMIT/${CI_COMMIT}"),
            ("5$ $$ ${CI", "5$ $$ ${CI"),
        ] {
            let job = serde_json::from_value::<PollJobResponse>(serde_json::json!({
                "job_id": 1,
                "pipeline_id": 1,
                "repo_id": 1,
                "name": "build",
                "commit_sha": "abc123",
                "script": [],
                "timeout": 60,
                "cache_key": template,
                "cache_paths": ["target"],
            }))
            .unwrap();
            let (key, _) = resolved_cache(&job, &env).unwrap().unwrap();
            assert_eq!(key, expected, "{template}");
        }
    }
}
