//! Subcommand handlers: `register` (one-shot registration) and `run` (register
//! if needed, then poll-and-execute loop).

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use rg_process::client_policy::{
    credential_server_transport, same_origin_redirect_policy, CredentialServerRefusal as Refusal,
    CredentialTransport,
};
use rg_process::packing::{Deadline, OutOfTime};

use crate::api::{
    append_log_before_exit, confirm_start, deregister_runner, download_workspace, finish_job,
    job_liveness, poll_job, publish_artifact_with_options, register_runner, report_end,
    report_end_before_exit, report_step, restore_cache, save_cache, save_cache_versioned,
    send_heartbeat, stage_artifact, upload_log, AnsweredTooLarge, Canceled, ClaimedJob, JobEnd,
    JobLiveness, PackingLimits,
};
use crate::config::{
    config_not_persisted_warning, identity_of_start, load_config, resolve_auth_token,
    resolve_runner, save_config, ResolvedRunner, RunnerCliArgs, RunnerIdentity,
};
use crate::executor::{
    job_container_name, job_variables, pack_artifact_with_hidden, resolved_artifacts,
    resolved_cache, run_job_docker, run_job_local,
};
use crate::job_mark::{retire_job, stop_abandoned_jobs, JobMark};
use crate::workspace::{
    job_artifact_path, keep_sweeping, prepare_directories, sweep_stale_job_entries, Unremoved,
    MAX_EXTERNAL_JOB_TIMEOUT_SECS, STALE_JOB_ENTRY_AGE,
};

/// Connect timeout (TCP + TLS handshake only) for the runner's HTTP client.
///
/// Mirrors `rg_core::net`'s outbound connect timeout so a dead/hung server can't
/// pin registration or the heartbeat task on the connect phase forever.
const RUNNER_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
mod shared_docker_daemon_tests {
    use super::{remove_job_container, CONTAINER_REMOVAL_TIMEOUT};
    use crate::executor::{job_container_name, run_job_docker};
    use std::time::Duration;

    async fn is_running(name: &str) -> bool {
        let output = tokio::process::Command::new("docker")
            .args(["inspect", "--format", "{{.State.Running}}", name])
            .output()
            .await
            .expect("inspect Docker container");
        output.status.success() && output.stdout == b"true\n"
    }

    #[tokio::test]
    #[ignore = "requires a shared Docker daemon with the ubuntu:24.04 image"]
    async fn stopping_one_same_id_job_leaves_the_other_runner_container_alive() {
        let workspace = tempfile::tempdir().expect("runner workspace");
        let first_name = job_container_name(42);
        let second_name = job_container_name(42);
        assert_ne!(first_name, second_name);

        let first_path = workspace.path().to_path_buf();
        let first_container = first_name.clone();
        let first = tokio::spawn(async move {
            run_job_docker(
                "ubuntu:24.04",
                "sleep 20",
                &[],
                &first_path,
                &first_container,
                &rg_process::docker_job::JobLimits::default(),
                rg_process::live_log::LiveOutput::channel().0,
                None,
                Default::default(),
            )
            .await
        });
        let second_path = workspace.path().to_path_buf();
        let second_container = second_name.clone();
        let second = tokio::spawn(async move {
            run_job_docker(
                "ubuntu:24.04",
                "sleep 20",
                &[],
                &second_path,
                &second_container,
                &rg_process::docker_job::JobLimits::default(),
                rg_process::live_log::LiveOutput::channel().0,
                None,
                Default::default(),
            )
            .await
        });

        let both_started = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if is_running(&first_name).await && is_running(&second_name).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();
        let second_survived = if both_started {
            remove_job_container(&first_name, CONTAINER_REMOVAL_TIMEOUT).await;
            is_running(&second_name).await
        } else {
            false
        };
        remove_job_container(&first_name, CONTAINER_REMOVAL_TIMEOUT).await;
        remove_job_container(&second_name, CONTAINER_REMOVAL_TIMEOUT).await;
        let first_result = first.await.expect("first runner joins");
        let second_result = second.await.expect("second runner joins");
        assert!(both_started, "both same-id jobs must start on the shared daemon: {first_result:?}, {second_result:?}");
        assert!(
            second_survived,
            "stopping the first runner removed the second container"
        );
    }

    /// A job whose script ends in `exec` leaves PID 1 to a program that
    /// waits only for its own children. A process the job orphaned is then
    /// reparented to it and, once it exits, stays a zombie — unless the
    /// container runs an init that reaps it.
    #[tokio::test]
    #[ignore = "requires a shared Docker daemon with the ubuntu:24.04 image"]
    async fn an_orphaned_grandchild_does_not_stay_a_zombie() {
        let workspace = tempfile::tempdir().expect("runner workspace");
        let name = job_container_name(43);
        // The orphan exits after a second; a second later the survey counts
        // zombies by the state field of every /proc/<pid>/stat.
        let script = "(sleep 1 &); \
            (sleep 2; for stat in /proc/[0-9]*/stat; do cut -d' ' -f3 \"$stat\"; done \
                | grep -c '^Z$' | sed 's/^/zombies=/') & \
            exec sleep 3";
        let (code, log) = run_job_docker(
            "ubuntu:24.04",
            script,
            &[],
            workspace.path(),
            &name,
            &rg_process::docker_job::JobLimits::default(),
            rg_process::live_log::LiveOutput::channel().0,
            None,
            Default::default(),
        )
        .await;
        remove_job_container(&name, CONTAINER_REMOVAL_TIMEOUT).await;
        assert_eq!(code, 0, "{log}");
        assert!(log.contains("zombies=0"), "{log}");
    }
}

/// Bounds of the job deadline the server may hand out, mirroring
/// `rg_core::ci::JOB_TIMEOUT_{MIN,MAX}_SECS`. Duplicated rather than imported:
/// the agent is a standalone binary that talks to the server over HTTP only and
/// deliberately does not link the server's crates.
const POLLED_TIMEOUT_MIN_SECS: i64 = 1;

/// Fallback deadline for a `timeout` field the server should never have sent.
const POLLED_TIMEOUT_FALLBACK_SECS: u64 = 3600;

/// The external runner knows the exact CI token minted for this poll. Sanitize
/// its captured output before upload, including a script's base64 encoding of
/// the token. The server independently verifies and removes raw signed tokens.
/// The job token a poll handed this runner, if it is long enough to mask.
fn polled_job_token(variables: Option<&serde_json::Value>) -> Option<String> {
    variables
        .and_then(|value| value.get("CI_JOB_TOKEN"))
        .and_then(serde_json::Value::as_str)
        .filter(|token| token.len() >= 4)
        .map(str::to_string)
}

fn mask_polled_job_token(log: &str, variables: Option<&serde_json::Value>) -> String {
    // The same rule the live view masks with, so the final log and what was
    // shown live agree.
    match polled_job_token(variables) {
        Some(token) => rg_process::log_mask::LogMask::new(&[token]).mask(log),
        None => log.to_owned(),
    }
}

#[cfg(test)]
mod unsaved_cache_tests {
    use super::{unsaved_cache, Canceled, OutOfTime};

    /// A job canceled over its cache is told of as one canceled over its artifact.
    #[test]
    fn only_a_canceled_job_is_not_successful_without_its_cache() {
        let canceled = unsaved_cache(1, "deps", &Canceled.into());
        assert!(canceled.fails_the_job);
        assert!(!canceled.said.contains("successful"), "{}", canceled.said);
        assert!(canceled.said.contains("canceled"), "{}", canceled.said);
        for error in [OutOfTime { seconds: 3 }.into(), anyhow::anyhow!("no disk")] {
            let unsaved = unsaved_cache(1, "deps", &error);
            assert!(!unsaved.fails_the_job);
            assert!(unsaved.said.contains("remains successful"));
        }
    }
}

#[cfg(test)]
mod token_mask_tests {
    use super::mask_polled_job_token;
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    #[test]
    fn exact_polled_token_and_its_encoded_output_are_removed() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJqb2JfaWQiOjU3fQ.signed-job-token";
        let variables = serde_json::json!({"CI_JOB_TOKEN": token});
        let log = format!("token={token}\nbase64={}\nfinished", STANDARD.encode(token));
        let masked = mask_polled_job_token(&log, Some(&variables));
        assert_eq!(masked, "token=***\nbase64=***\nfinished");
    }

    #[test]
    fn wrapped_base64_from_echoing_the_polled_token_is_removed() {
        let token = "signed-job-token".repeat(12);
        let variables = serde_json::json!({"CI_JOB_TOKEN": token});
        let encoded = STANDARD.encode(format!("{token}\n"));
        let wrapped = encoded
            .as_bytes()
            .chunks(76)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(wrapped.contains('\n'));
        assert_eq!(mask_polled_job_token(&wrapped, Some(&variables)), "***");
    }
}

/// Turn the polled `timeout` field into the deadline this job runs under.
///
/// The server resolves and range-checks the value before it goes on the wire,
/// so the fallback is a guard against a server that is broken or not the version
/// this agent expects — and it says so, instead of quietly running the job for a
/// different length of time than the pipeline asked for.
fn resolve_polled_timeout(job_id: i64, polled: i64) -> u64 {
    if (POLLED_TIMEOUT_MIN_SECS..=MAX_EXTERNAL_JOB_TIMEOUT_SECS).contains(&polled) {
        u64::try_from(polled).unwrap_or(POLLED_TIMEOUT_FALLBACK_SECS)
    } else {
        tracing::warn!(
            job_id,
            polled_timeout_seconds = polled,
            effective_timeout_seconds = POLLED_TIMEOUT_FALLBACK_SECS,
            "server sent a job timeout outside {POLLED_TIMEOUT_MIN_SECS}..={MAX_EXTERNAL_JOB_TIMEOUT_SECS} seconds; using the agent default"
        );
        POLLED_TIMEOUT_FALLBACK_SECS
    }
}

/// Build the runner's HTTP client.
///
/// It sets **only** `connect_timeout`, deliberately NOT a global request
/// `.timeout(...)`: `cmd_run` long-polls the job queue (`/jobs/poll?timeout=30`)
/// and streams potentially large workspace / cache archives, both of which a
/// whole-request timeout would abort. Bounding just the handshake still stops a
/// dead peer from hanging the runner, while leaving long-poll and big transfers
/// intact. The short, must-stay-snappy calls layer their own per-request
/// timeout on top (see [`crate::api::send_heartbeat`]).
fn build_runner_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(RUNNER_CONNECT_TIMEOUT)
        .redirect(same_origin_redirect_policy())
        .build()
        .expect("failed to build runner HTTP client: no native TLS backend available")
}

fn require_confidential_runner_server(server: &str, allow_insecure_http: bool) -> Result<()> {
    match credential_server_transport(server, true, allow_insecure_http) {
        Ok(CredentialTransport::InsecureHttpAllowed) => {
            tracing::warn!(
                "allow_insecure_http is enabled: runner credentials may cross plaintext HTTP"
            );
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(Refusal::NotAUrl(error)) => Err(anyhow::Error::msg(error)
            .context("runner server must be an absolute http(s) URL")),
        Err(Refusal::NoHost) => anyhow::bail!("runner server URL must name a host"),
        Err(Refusal::UserInfo) => {
            anyhow::bail!("runner server URL must not contain user information")
        }
        Err(Refusal::PlaintextRemote) => anyhow::bail!(
            "runner server uses plaintext HTTP on a non-loopback host; use HTTPS, keep local development on localhost/loopback, or explicitly set --allow-insecure-http / allow_insecure_http = true"
        ),
        Err(Refusal::UnsupportedScheme(scheme)) => {
            anyhow::bail!("runner server URL must use http or https, not {scheme}")
        }
    }
}

/// Handle `plombir-git-runner register`: register a runner and optionally persist
/// its token to the config file.
///
/// The config file is read first, and every setting resolves `CLI arg > config
/// file > built-in default` through the same [`resolve_runner`] that `run` uses.
/// Before that this command ignored `runner.toml` entirely: `--server` carried a
/// clap default, so a runner whose config already pointed at a remote server
/// registered against `127.0.0.1:8080` instead — and with `--save` that localhost
/// was then written back over the operator's own value, taking `name` and
/// `labels` with it.
pub struct RegisterCommand {
    pub server: Option<String>,
    pub allow_insecure_http: bool,
    pub repository: Option<String>,
    pub name: Option<String>,
    /// Legacy comma-separated input kept for CLI compatibility.
    pub labels: Option<String>,
    /// Structural `--label` values, one element per occurrence.
    pub label: Vec<String>,
    pub save: bool,
    pub auth_token: Option<String>,
    pub config: String,
}

pub async fn cmd_register(command: RegisterCommand) -> Result<()> {
    let RegisterCommand {
        server,
        allow_insecure_http,
        repository,
        name,
        labels,
        label,
        save,
        auth_token,
        config,
    } = command;
    // Same read-or-fail contract as `run`: a missing file is the legitimate
    // "no config yet", anything unreadable aborts rather than quietly becoming
    // "no config" and registering against the wrong server.
    let cfg = load_config(&config)?;
    // `register` mints a fresh identity by definition, so any `runner_id` /
    // `token` already in the file is deliberately not fed into the resolution —
    // only `server`, `name` and `labels` are.
    let ResolvedRunner {
        server,
        allow_insecure_http,
        repository,
        name,
        labels: labels_vec,
        ..
    } = resolve_runner(
        RunnerCliArgs {
            server,
            allow_insecure_http,
            repository,
            name,
            labels,
            label,
            token: None,
            runner_id: None,
            ..RunnerCliArgs::default()
        },
        cfg.as_ref(),
    )?;

    let repository = repository.context(
        "runner registration requires --repository owner/repo or a repository key in runner.toml",
    )?;

    let auth_token = resolve_auth_token(auth_token)
        .context("runner registration requires --auth-token or PLOMBIR_GIT_AUTH_TOKEN")?;
    require_confidential_runner_server(&server, allow_insecure_http)?;
    let client = build_runner_client();

    println!(
        "Registering runner '{}' for {} with {}...",
        name, repository, server
    );
    let (runner_id, token) = register_runner(
        &client,
        &server,
        &repository,
        &name,
        &labels_vec,
        &auth_token,
    )
    .await?;
    println!("Runner registered successfully!");
    println!("  ID:    {}", runner_id);
    println!("  Token: {}", token);

    if save {
        // Merge onto what the file already holds instead of writing a fresh
        // `RunnerConfig`: a wholesale write drops every key this invocation did
        // not name, so `register --save --name x` used to erase the operator's
        // `server` and `labels`.
        let mut saved = cfg.unwrap_or_default();
        saved.server = Some(server);
        saved.allow_insecure_http = Some(allow_insecure_http);
        saved.runner_id = Some(runner_id);
        saved.token = Some(token.clone());
        saved.repository = Some(repository);
        saved.name = Some(name);
        saved.labels = Some(labels_vec);
        // `--config`, not a hardcoded `~/.plombir-git/runner.toml`: `run` reads the
        // path it was given, so writing the identity anywhere else means `run`
        // never finds it and registers yet another runner on every start.
        save_config(&config, &saved)?;
        println!("  Config saved to {}", config);
    }

    Ok(())
}

/// Handle `plombir-git-runner run`: resolve/register the runner, then run the
/// poll-and-execute loop until this process is asked to stop.
/// Pack and publish the artifact this job declared, if it declared one.
///
/// Returns the line to append to the job log when something went wrong, and
/// `None` when there was nothing to publish or the publication succeeded.
#[allow(clippy::too_many_arguments)]
async fn publish_job_artifact(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    token: &str,
    job: &crate::api::PollJobResponse,
    taken: Option<(String, Vec<String>)>,
    workspace: &std::path::Path,
    limits: PackingLimits,
) -> Option<Unpublished> {
    let artifact = match &taken {
        Some((name, paths)) => crate::executor::actions_artifact_of(name, paths).map(Some),
        None => resolved_artifacts(job),
    };
    let (name, paths) = match artifact {
        Ok(Some(spec)) => spec,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                job_id = job.job_id,
                error = %format!("{error:#}"),
                "invalid artifact configuration; nothing was published"
            );
            return Some(Unpublished {
                said: format!("CI artifact was not published; job remains successful: {error:#}"),
                fails_the_job: false,
            });
        }
    };

    // Packed beside the workspace rather than inside it: an archive written
    // into the very tree it is packing races the walk that is reading it.
    let archive = job_artifact_path(workspace);
    let pack_workspace = workspace.to_path_buf();
    let include_hidden = job.steps.is_none();
    let about = (client, server, runner_id, job.claimed(), token);
    let packed = limits.pack(about, &archive, move |archive, most, stop| {
        pack_artifact_with_hidden(&pack_workspace, &paths, archive, most, stop, include_hidden)
    });

    let outcome = match packed.await {
        Ok(()) => {
            match stage_artifact(client, server, runner_id, job.claimed(), token, &archive).await {
                Ok(staged) => {
                    publish_artifact_with_options(
                        client,
                        server,
                        runner_id,
                        job.claimed(),
                        token,
                        &name,
                        &staged,
                        None,
                        false,
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    if let Err(error) = tokio::fs::remove_file(&archive).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                job_id = job.job_id,
                path = %archive.display(),
                %error,
                "failed to remove the packed artifact archive"
            );
        }
    }

    let is_actions_job = job.steps.is_some();
    match outcome {
        Ok(published) => published.warning.map(|warning| Unpublished {
            said: format!("warning: {warning}"),
            fails_the_job: false,
        }),
        Err(error) => {
            let fails_the_job = if error
                .chain()
                .any(|cause| cause.is::<crate::executor::NoArtifactFiles>())
            {
                None
            } else {
                match rg_process::archive_limit::refusal(&error) {
                    Some(refusal) => {
                        Some(format!("the archive of its artifact '{name}' {refusal}"))
                    }
                    None if error.is::<AnsweredTooLarge>() => Some(format!(
                        "its artifact '{name}' was not published: {error:#}"
                    )),
                    None if error.is::<OutOfTime>() => {
                        Some(format!("its artifact '{name}' {error}"))
                    }
                    None if error.is::<Canceled>() => Some(error.to_string()),
                    // M6: for Actions jobs, archive write/staging/HTTP errors fail
                    // the job consistently regardless of upload count. Native CI
                    // keeps its non-fatal warning policy.
                    None if is_actions_job => Some(format!(
                        "its artifact '{name}' was not published: {error:#}"
                    )),
                    None => None,
                }
            };
            if let Some(why) = fails_the_job {
                tracing::info!(
                    job_id = job.job_id,
                    artifact = %name,
                    error = %format!("{error:#}"),
                    "the artifact was given up; the job failed"
                );
                return Some(Unpublished {
                    said: format!("The job failed: {why}"),
                    fails_the_job: true,
                });
            }
            tracing::warn!(
                job_id = job.job_id,
                artifact = %name,
                error = %format!("{error:#}"),
                "artifact publication failed; job remains successful"
            );
            Some(Unpublished {
                said: format!(
                    "CI artifact '{name}' was not published; job remains successful: {error:#}"
                ),
                fails_the_job: false,
            })
        }
    }
}

/// What comes of a cache that was not saved.
///
/// The job stays successful: a cache is an optimisation, not a result. The notice goes
/// into the job log for the same reason the artifact one does: whoever has to act on a
/// build that keeps recompiling from scratch is reading the pipeline, not this
/// process's stderr. Only a job that was canceled meanwhile has not succeeded.
fn unsaved_cache(job_id: i64, key: &str, error: &anyhow::Error) -> Unpublished {
    if error.is::<crate::api::CachePresent>() {
        return Unpublished {
            said: format!("CI cache '{key}' already present; kept the first archive"),
            fails_the_job: false,
        };
    }
    if error.is::<Canceled>() {
        tracing::info!(job_id, cache_key = %key, "the cache was given up: {error}");
        return Unpublished {
            said: format!("CI cache '{key}' was not saved: {error}"),
            fails_the_job: true,
        };
    }
    tracing::warn!(
        job_id,
        cache_key = %key,
        error = %format!("{error:#}"),
        "cache save failed; job remains successful"
    );
    let why = match rg_process::archive_limit::refusal(error) {
        Some(refusal) => format!("its archive {refusal}"),
        None if error.is::<OutOfTime>() => format!("its archive {error}"),
        None => format!("{error:#}"),
    };
    Unpublished {
        said: format!("CI cache '{key}' was not saved; job remains successful: {why}"),
        fails_the_job: false,
    }
}

/// An artifact or a cache that was not published.
struct Unpublished {
    /// The line for the log of the job.
    said: String,
    /// One that is too large, for the server's limit or for whoever answered `413`,
    /// fails its job, as `actions/upload-artifact` does, and so does one that the job
    /// has no time left to pack or that it was canceled over. Any other failure leaves
    /// the exit code of the script the answer.
    fails_the_job: bool,
}

/// Inputs to the long-running runner command.
///
/// Keep the command boundary typed: all fields originate in Clap, but both the
/// dedicated binary and the deprecated `plombir-git runner` alias call it.
pub struct RunCommand {
    pub server: Option<String>,
    pub allow_insecure_http: bool,
    pub repository: Option<String>,
    pub name: Option<String>,
    /// Legacy comma-separated input kept for CLI compatibility.
    pub labels: Option<String>,
    /// Structural `--label` values, one element per occurrence.
    pub label: Vec<String>,
    pub token: Option<String>,
    pub runner_id: Option<i64>,
    pub auth_token: Option<String>,
    /// `--job-memory` / `--job-cpus` / `--job-pids`: the operator's ceiling for
    /// every job container, over `runner.toml`'s `job_*` keys.
    pub job_memory: Option<String>,
    pub job_cpus: Option<String>,
    pub job_pids: Option<u64>,
    /// `--tool-cache-max-mb`: what the tool caches may take together; `0` is no
    /// limit.
    pub tool_cache_max_mb: Option<u64>,
    /// `--containers-only`: run no job on this host.
    pub containers_only: bool,
    pub config: String,
}

/// What the operator allows the jobs of this runner.
#[derive(Debug, Clone, Default)]
pub struct JobRules {
    /// The ceiling of every job container.
    pub limits: rg_process::docker_job::JobLimits,
    /// Run no job on this host: one without an `image:` fails, and nothing of it
    /// is run.
    pub containers_only: bool,
    /// The image of a job that names none, by a label it asks for.
    pub label_images: rg_process::label_images::LabelImages,
    /// What the tool caches of all refs may take on this machine together; `None`
    /// is no limit.
    pub tool_caches_max_bytes: Option<u64>,
    /// Whether the group may write to the directories of this runner.
    pub state_permissions: rg_process::StateCreationPermissions,
}

impl From<rg_process::docker_job::JobLimits> for JobRules {
    fn from(limits: rg_process::docker_job::JobLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
}

pub async fn cmd_run(command: RunCommand) -> Result<()> {
    let RunCommand {
        server,
        allow_insecure_http,
        repository,
        name,
        labels,
        label,
        token,
        runner_id,
        auth_token,
        job_memory,
        job_cpus,
        job_pids,
        tool_cache_max_mb,
        containers_only,
        config,
    } = command;
    // Resolve config: CLI args > config file > defaults.
    //
    // A missing file is fine (`None` — fall back to flags and auto-registration),
    // but an unreadable or malformed one aborts the start instead of silently
    // degrading to "no config": continuing would re-register the runner under a
    // fresh identity and leave the operator's file quietly ignored.
    let cfg = load_config(&config)?;
    let (runner_id, token) = identity_of_start(runner_id, token)?;
    let ResolvedRunner {
        server: server_url,
        state_permissions,
        allow_insecure_http,
        identity,
        repository: resolved_repository,
        name: resolved_name,
        labels: resolved_labels,
        job_limits,
        tool_caches_max_bytes,
        containers_only,
        label_images,
    } = resolve_runner(
        RunnerCliArgs {
            server,
            allow_insecure_http,
            repository,
            name,
            labels,
            label,
            token,
            runner_id,
            job_memory,
            job_cpus,
            job_pids,
            tool_cache_max_mb,
            containers_only,
        },
        cfg.as_ref(),
    )?;
    tracing::info!(%job_limits, "Job containers start under these limits");
    if containers_only {
        tracing::info!("This runner runs jobs only in containers: one without an image is refused");
    }
    if let Some(host) = job_limits.cpus_beyond_this_host() {
        tracing::warn!(
            cpus = job_limits.cpus(),
            host_cpus = host,
            "the job CPU quota is above the CPUs this machine has; a Docker daemon on this \
             machine refuses every job with it — lower --job-cpus / job_cpus unless DOCKER_HOST \
             points at a bigger one"
        );
    }
    // Install before the startup sweep: cache archives, workspaces, artifact
    // spools and every child job process inherit this process-wide policy.
    state_permissions.install();
    prepare_directories(state_permissions)?;
    tracing::info!(
        state_permissions = %state_permissions,
        umask = %format!("{:04o}", state_permissions.umask()),
        regular_file_mode = %format!("{:04o}", state_permissions.regular_file_mode()),
        directory_mode = %format!("{:04o}", state_permissions.directory_mode()),
        "Installed the process-wide creation policy for runner-owned state"
    );
    let resolved_server = server_url.as_str();
    require_confidential_runner_server(resolved_server, allow_insecure_http)?;

    // First what still runs: a runner that was killed stopped nothing of its job.
    // It goes before this one takes any work, and before the files under it do.
    // What could not be stopped now, the loop below tries again.
    stop_abandoned_jobs().await;

    // A job normally retires its checkout and transfer archives on every path
    // this process survives. A previous SIGKILL, OOM kill or container restart
    // ran none of those cleanups, so reclaim entries old enough that no valid
    // externally-run job can still own them before this process takes work.
    let mut unremoved = Unremoved::default();
    sweep_stale_job_entries(STALE_JOB_ENTRY_AGE, &mut unremoved).await;
    // The same for the Docker side: a steps container is started detached and
    // does nothing on its own, so one a killed runner left keeps its memory
    // and the job's workspace mount until something removes it.
    rg_process::ci_services::sweep_orphans(std::ffi::OsStr::new("docker")).await;

    let client = build_runner_client();

    let (resolved_id, resolved_token) = match identity {
        // The identity came from `--runner-id`/`--token` or from the config file.
        // Registering again would mint a duplicate runner row and a second token
        // for a machine that already has both.
        RunnerIdentity::Existing { runner_id, token } => (runner_id, token),
        RunnerIdentity::Register => {
            let repository = resolved_repository.as_deref().context(
                "runner auto-registration requires --repository owner/repo or a repository key in runner.toml",
            )?;
            println!(
                "Registering runner '{}' for {} with {}...",
                resolved_name, repository, resolved_server
            );
            let auth_token = resolve_auth_token(auth_token).context(
                "runner auto-registration requires --auth-token or PLOMBIR_GIT_AUTH_TOKEN; \
                 alternatively pass --runner-id and --token",
            )?;
            let (id, tok) = register_runner(
                &client,
                resolved_server,
                repository,
                &resolved_name,
                &resolved_labels,
                &auth_token,
            )
            .await?;
            println!("Registered! ID={}, Token={}", id, tok);

            // Save for future runs — the half that makes the resolution above
            // worth anything: the next start reads these back instead of
            // registering all over again.
            let mut updated_cfg = cfg.clone().unwrap_or_default();
            updated_cfg.server = Some(resolved_server.to_string());
            updated_cfg.allow_insecure_http = Some(allow_insecure_http);
            updated_cfg.runner_id = Some(id);
            updated_cfg.token = Some(tok.clone());
            updated_cfg.repository = Some(repository.to_string());
            updated_cfg.name = Some(resolved_name.clone());
            updated_cfg.labels = Some(resolved_labels);
            match save_config(&config, &updated_cfg) {
                Ok(()) => println!("Config saved to {}", config),
                // Not fatal: this run is already registered and fully usable.
                // But the failure must be visible — otherwise the only symptom
                // is a missing line on stdout and a server that collects a new
                // duplicate runner on every restart.
                Err(error) => tracing::warn!("{}", config_not_persisted_warning(&config, &error)),
            }

            (id, tok)
        }
    };

    println!(
        "Runner {} started (server={})",
        resolved_name, resolved_server
    );

    // The poll-and-execute loop is the runner's whole working life; it returns
    // when the operator asks this process to stop.
    let jobs = run_jobs_until_shutdown(
        client,
        resolved_server.to_string(),
        resolved_id,
        resolved_token,
        JobRules {
            limits: job_limits,
            containers_only,
            label_images,
            tool_caches_max_bytes,
            state_permissions,
        },
        shutdown_requested(),
    );
    tokio::select! {
        () = jobs => {}
        () = keep_sweeping(unremoved, state_permissions, tool_caches_max_bytes) => {}
    }

    Ok(())
}

/// Reports each step of a job of steps to the server as it starts and ends.
struct HttpStepReporter<'a> {
    client: &'a reqwest::Client,
    server: &'a str,
    runner_id: i64,
    job: ClaimedJob,
    token: &'a str,
    held: &'a HeldJob,
    /// When `true`, an end-of-job artifact still has to be published after
    /// `run_job_steps` returns, so a zero exit code must not mark the job
    /// `Ended(success)` ahead of publication.
    defer_success: bool,
}

impl rg_process::ci_steps::StepReporter for HttpStepReporter<'_> {
    async fn started(&mut self, number: usize) {
        self.held.begun();
        report_step(
            self.client,
            self.server,
            self.runner_id,
            self.job,
            self.token,
            number,
            &serde_json::json!({ "status": "running" }),
        )
        .await;
    }

    async fn finished(&mut self, result: &rg_process::ci_steps::StepResult) {
        report_step(
            self.client,
            self.server,
            self.runner_id,
            self.job,
            self.token,
            result.number,
            &serde_json::json!({
                "status": result.outcome.as_str(),
                "conclusion": result.conclusion.as_str(),
                "exit_code": result.exit_code,
                "log": result.log,
            }),
        )
        .await;
    }

    fn job_ended(&mut self, exit_code: i32, outputs: &std::collections::BTreeMap<String, String>) {
        if self.defer_success && exit_code == 0 {
            return;
        }
        self.held.ended(&JobEnd::of(exit_code, outputs.clone()));
    }
}

/// Longest a runner that is stopping waits until its job's container is gone.
///
/// It will be `SIGKILL`ed if it dawdles, so a Docker daemon that does not answer
/// must cost a bounded pause, not the whole remaining grace period.
const CONTAINER_REMOVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// Longest a runner that goes on waits until the container of a job it stopped
/// is gone, and with it the report that the job has ended.
///
/// As long as the server keeps the concurrency group of a canceled job for that
/// report (`STOP_PATIENCE` in `rg_db::ops::pipeline_concurrency_ops`), and it
/// starts later. So a report sent without a proof frees nothing any more; it only
/// says that this runner may be given work.
const CONTAINER_STOP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Between two attempts to remove a container that is still there.
const CONTAINER_REMOVAL_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Remove the container a job ran in and its services, and try again for as long
/// as `patience` allows. Whether all of it is shown to be gone.
///
/// The Docker client is attached to the container, but the container is not this
/// process's child: killing the docker *client* leaves it running, so it has to be
/// removed by name. While the answer is `false` it may still be at work.
async fn remove_job_container(container_name: &str, patience: std::time::Duration) -> bool {
    let owner = [container_name.to_string()];
    let removal = async {
        while let Err(error) = rg_process::ci_services::remove_everything_of(
            std::ffi::OsStr::new("docker"),
            &owner,
            &[],
        )
        .await
        {
            tracing::warn!(container_name, %error, "failed to remove the job's docker container");
            tokio::time::sleep(CONTAINER_REMOVAL_RETRY).await;
        }
    };
    match tokio::time::timeout(patience, removal).await {
        Ok(()) => true,
        Err(_) => {
            tracing::warn!(
                container_name,
                "the job's docker container was not shown to be gone within {patience:?}; it may \
                 still be running"
            );
            false
        }
    }
}

/// The exact name of the running job container, or `None`.
type LiveContainer = std::sync::Mutex<Option<String>>;

fn remember_live_container(slot: &LiveContainer, container_name: String) {
    *slot
        .lock()
        .expect("the live-container slot is not poisoned") = Some(container_name);
}

fn forget_live_container(slot: &LiveContainer) -> Option<String> {
    slot.lock()
        .expect("the live-container slot is not poisoned")
        .take()
}

/// What the log of a job says that a stop of its runner interrupted.
const INTERRUPTED_NOTICE: &str = "[plombir-git-runner] This job was ended: its runner was stopped \
while the job ran. How far the job got is unknown, so it is not run again by itself.";

/// What the log of a job without an image says that a runner with
/// `containers_only` was handed.
const REFUSED_HOST_JOB: &str = "[plombir-git-runner] This job names no container image, and its \
runner runs jobs only in containers (containers_only). Nothing of the job was run. Give it an \
`image:` (`container:` in an Actions workflow), have the operator of the runner name an image for \
a label of the job (label_images), or send it with `tags:` (`runs-on:`) to a runner that runs jobs \
on its own machine.";

/// What the log of a job without an image says that a server handed out without
/// its labels, to a runner that has images for some.
const REFUSED_UNLABELLED_JOB: &str = "[plombir-git-runner] This job names no container image. Its \
runner has images for labels (label_images), but this server is too old to say which labels the job \
asks for. Nothing of the job was run. Upgrade the server, or give the job an `image:` (`container:` \
in an Actions workflow).";

/// How far this runner is with the job it holds.
enum Progress {
    /// It fetches the sources, the cache or the services. Nothing the job says
    /// has run, so any runner may start it afresh.
    Preparing,
    /// Its script or its first step has begun, and how far it got is not known.
    Begun,
    Ended(JobEnd),
}

/// The job the poll loop is at: what the heartbeat beside it names, and what the
/// stop path hands back, if nothing of it has run, or reports.
#[derive(Default)]
struct HeldJob(std::sync::Mutex<Option<(ClaimedJob, Progress)>>);

impl HeldJob {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<(ClaimedJob, Progress)>> {
        self.0.lock().expect("the held-job slot is not poisoned")
    }

    fn take_on(&self, job: ClaimedJob) {
        *self.slot() = Some((job, Progress::Preparing));
    }

    /// The job's first command is about to run: from here on a stop does not hand
    /// it back. Said ahead of that command, and again with every step.
    fn begun(&self) {
        if let Some((_, progress)) = &mut *self.slot() {
            if matches!(progress, Progress::Preparing) {
                *progress = Progress::Begun;
            }
        }
    }

    /// The job's own work is over and `end` is what became of it: from here on a
    /// stop reports that. Said as soon as it is known, ahead of anything that
    /// waits on the server or on Docker; said again, it replaces what was said
    /// before.
    fn ended(&self, end: &JobEnd) {
        if let Some((_, progress)) = &mut *self.slot() {
            *progress = Progress::Ended(end.clone());
        }
    }

    fn current(&self) -> Option<ClaimedJob> {
        self.slot().as_ref().map(|(job, _)| *job)
    }

    fn release(&self) -> Option<(ClaimedJob, Progress)> {
        self.slot().take()
    }
}

/// Resolve when this process is interrupted from a terminal.
///
/// A handler that cannot be installed parks forever instead of resolving:
/// reporting "the operator asked us to stop" because the *listener* failed would
/// shut a healthy runner down the moment it started.
async fn ctrl_c_requested() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(
            %error,
            "cannot listen for Ctrl-C; this runner will not settle its job when interrupted"
        );
        std::future::pending::<()>().await;
    }
}

/// Resolve when the operator asks this process to stop.
///
/// Both spellings are honoured because both are how a runner is actually
/// stopped: `SIGINT` when someone runs it in a terminal, and `SIGTERM` — the one
/// that happens on every deploy — from `docker stop`, `docker compose down` and
/// systemd. Without a handler for the second, a *planned* restart is
/// indistinguishable from a crash: the job the runner was holding stays
/// `running` until the stuck-job sweep reclaims it minutes later, and the runner
/// stays in the pool until its heartbeat expires.
#[cfg(unix)]
async fn shutdown_requested() {
    use tokio::signal::unix::{signal, SignalKind};

    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                () = ctrl_c_requested() => {}
                _ = terminate.recv() => {}
            }
        }
        // Not fatal — Ctrl-C still stops this runner cleanly — but the operator
        // has to be told that the signal a container stop sends will not.
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot listen for SIGTERM; a container stop will kill this runner instead of \
                 letting it settle its job"
            );
            ctrl_c_requested().await;
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_requested() {
    ctrl_c_requested().await;
}

/// How often a running job asks the server whether it is still this runner's
/// to run. Half the runner heartbeat: a canceled job stops within this period,
/// and the question is one indexed read.
pub(crate) const JOB_LIVENESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the end of a job waits for the last of its live view to be sent. The
/// whole log follows it.
const LIVE_VIEW_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// Run `job`, bounded by its own timeout, with `view` beside it. A server that takes
/// a piece of the view and does not answer costs the job no time of its own: it has
/// run, and is not ended for that by its timeout.
async fn beside_its_view<T>(
    job: impl std::future::Future<Output = T>,
    view: impl std::future::Future<Output = ()>,
) -> T {
    tokio::pin!(job);
    tokio::pin!(view);
    tokio::select! {
        ran = &mut job => {
            if tokio::time::timeout(LIVE_VIEW_PATIENCE, view).await.is_err() {
                tracing::warn!("the server did not take the end of the live log in time");
            }
            ran
        }
        () = &mut view => job.await,
    }
}

/// Drive `execution` while asking, every `interval`, whether the job is still
/// this runner's. The first [`JobLiveness::Disowned`] drops the execution —
/// `run_job_local` kills its process tree on drop — and comes back as `None`.
/// [`JobLiveness::Unknown`] is not a cancellation: a server that is restarting
/// must not kill every build in flight.
///
/// Before this the runner never asked: a cancellation was a write on the
/// server that the work it was meant to stop could not see, so a canceled
/// deploy ran to its timeout and then published its cache (card_a0377b61860e).
pub(crate) async fn while_job_is_owned<T, Ask, AskFuture>(
    execution: impl std::future::Future<Output = T>,
    interval: std::time::Duration,
    mut ask: Ask,
) -> Option<T>
where
    Ask: FnMut() -> AskFuture,
    AskFuture: std::future::Future<Output = JobLiveness>,
{
    let watch = async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The immediate first tick: `start` has just answered for this job.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if ask().await == JobLiveness::Disowned {
                return;
            }
        }
    };
    tokio::pin!(execution);
    tokio::pin!(watch);
    tokio::select! {
        // A job that finished in the same instant is kept; whether its output
        // may still be published is asked again before publishing.
        biased;
        output = &mut execution => Some(output),
        () = &mut watch => None,
    }
}

/// Poll for jobs and execute them until `shutdown` resolves, then settle the job
/// at hand and leave the pool.
///
/// Split out of [`cmd_run`] with the stop signal as an argument so the stop path
/// can be driven by a test. What has to be proven is that a runner being stopped
/// reaches `POST /runners/{id}/deregister` and that the job it was holding comes
/// back as `pending` without the stuck-job sweep — and a process-wide signal
/// cannot prove it without taking the test binary down with the runner.
///
/// The order on the way out is not arbitrary. The heartbeat stops first, so a
/// tick cannot land behind the deregistration and re-announce a runner that has
/// just left; the interrupted container is removed next, while its job id is
/// still known here; the deregistration goes last, because it is what returns
/// the job to the pool and any other runner may pick it up the moment it lands.
///
/// Only a job this runner interrupted is returned. One that had ended, and whose
/// end the server had not taken yet, is reported once more instead: it has run.
pub async fn run_jobs_until_shutdown(
    client: reqwest::Client,
    server: String,
    runner_id: i64,
    token: String,
    rules: impl Into<JobRules>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    run_jobs_until_shutdown_checking_every(
        client,
        server,
        runner_id,
        token,
        rules,
        shutdown,
        JOB_LIVENESS_INTERVAL,
    )
    .await;
}

/// [`run_jobs_until_shutdown`] with the period a running job asks whether it
/// was canceled as a parameter — the half that proves a cancellation stops the
/// work lives in `rg-http`, and fifteen seconds per case is not a test budget.
pub async fn run_jobs_until_shutdown_checking_every(
    client: reqwest::Client,
    server: String,
    runner_id: i64,
    token: String,
    rules: impl Into<JobRules>,
    shutdown: impl std::future::Future<Output = ()>,
    liveness_interval: std::time::Duration,
) {
    // What killed runners of this machine left at work is stopped before the
    // first question for a job, and before each one for as long as that fails. So
    // is a container of its own that this runner could not remove.
    let mut nothing_abandoned = false;
    // Whether the server has shown that it reads which jobs a runner names: it
    // counts the attempts of a job since the same version (protocol 9).
    let server_reads_names = AtomicBool::new(false);
    // Whether it took the end of every job this runner has had.
    let every_end_was_taken = AtomicBool::new(true);
    let (server_reads_names, every_end_was_taken) = (&server_reads_names, &every_end_was_taken);
    let held = std::sync::Arc::new(HeldJob::default());
    // Heartbeat task (every 30s).
    let heartbeat = tokio::spawn({
        let held = held.clone();
        let client = client.clone();
        let server = server.clone();
        let token = token.clone();
        async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                send_heartbeat(&client, &server, runner_id, &token, held.current()).await;
            }
        }
    });

    let live_container = LiveContainer::default();
    let client = &client;
    let server = server.as_str();
    let token = token.as_str();
    let live_container = &live_container;
    let JobRules {
        limits,
        containers_only,
        label_images,
        tool_caches_max_bytes,
        state_permissions,
    } = rules.into();
    let job_limits = &limits;
    let held = &*held;
    let mut shutdown = std::pin::pin!(shutdown);

    // Main job polling loop
    loop {
        // Between two jobs, never beside one: a process this runner is starting
        // has, for a moment, everything open that the runner has.
        if !nothing_abandoned {
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                nothing_left = stop_abandoned_jobs() => nothing_abandoned = nothing_left,
            }
        }
        // One poll-and-execute cycle as a single future, so a stop request is
        // honoured *inside* a running job and not only between two of them: a
        // ten-minute job would otherwise outlive the container's grace period
        // and be `SIGKILL`ed, which is the very outcome this path exists to
        // avoid. Dropping the cycle cancels the job — `run_job_local` kills its
        // shell on drop, and the docker branch is cleaned up below.
        //
        // A job whose container would not go keeps its mark and its workspace:
        // by the mark `stop_abandoned_jobs` finds both once the job is over.
        let container_is_gone = AtomicBool::new(true);
        let cycle = async {
            match poll_job(
                client,
                server,
                runner_id,
                token,
                containers_only,
                &label_images,
            )
            .await
            {
                Ok(Some(mut job)) => {
                    let claimed = job.claimed();
                    // From here on a job with an image of its label is a job in a
                    // container like any other.
                    let of_label = match &job.image {
                        Some(_) => None,
                        None => label_images.of(job.tags.as_deref().unwrap_or_default()),
                    };
                    if let Some(found) = of_label {
                        job.image = Some(found.image.clone());
                    }
                    let of_label = of_label.map(|found| found.said("label_images"));
                    let job = job;
                    held.take_on(claimed);
                    server_reads_names.fetch_or(claimed.attempt.is_some(), Ordering::Relaxed);
                    println!(
                        "→ Job #{}: {} (image={})",
                        job.job_id,
                        job.name,
                        job.image.as_deref().unwrap_or("local")
                    );

                    // The last two things said about a job.
                    let end_job = |log: &str, end: JobEnd| {
                        let log = log.to_string();
                        let variables = job.variables.as_ref();
                        async move {
                            held.ended(&end);
                            upload_log(client, server, runner_id, claimed, token, &log, variables)
                                .await;
                            let taken =
                                report_end(client, server, runner_id, claimed, token, &end).await;
                            every_end_was_taken.fetch_and(taken, Ordering::Relaxed);
                        }
                    };

                    // Start — and stop right here unless the server says it is
                    // this runner's to run. Refused, it was canceled between the
                    // poll and now, usually; unconfirmed, it may go to another
                    // runner. Nothing was downloaded, so there is nothing to
                    // undo here, and what the server has of it, it settles once
                    // this runner no longer names the job.
                    if !confirm_start(client, server, runner_id, claimed, token).await {
                        println!(
                            "  ✗ the server did not confirm the start of job #{} — skipped",
                            job.job_id
                        );
                        return;
                    }

                    // A server that knows the setting never hands such a job out.
                    // Without an image everything of a job runs on this host:
                    // its script, its steps and the JavaScript of its actions.
                    if containers_only && job.image.is_none() {
                        tracing::warn!(
                            job_id = job.job_id,
                            "refused a job without an image: this runner runs jobs only in containers"
                        );
                        end_job(REFUSED_HOST_JOB, JobEnd::failed()).await;
                        return;
                    }
                    if job.image.is_none() && job.tags.is_none() && !label_images.is_empty() {
                        tracing::warn!(
                            job_id = job.job_id,
                            "refused a job without an image: this server does not say which labels \
                             it asks for, and this runner has images for labels"
                        );
                        end_job(REFUSED_UNLABELLED_JOB, JobEnd::failed()).await;
                        return;
                    }

                    let workspace = async {
                        crate::workspace::see_directories(state_permissions).await?;
                        download_workspace(client, server, runner_id, claimed, token).await
                    };
                    let workspace = match workspace.await {
                        Ok(workspace) => workspace,
                        Err(error) => {
                            let log = format!("Failed to prepare job workspace: {error}");
                            end_job(&log, JobEnd::failed()).await;
                            return;
                        }
                    };

                    // Execute in the exact commit snapshot assigned by the server.
                    let script_str = job.script.join("\n");
                    let mut variables = job_variables(job.variables.as_ref());
                    variables.push(("HOME".into(), workspace.to_string_lossy().into_owned()));
                    let cache = match resolved_cache(&job, &variables) {
                        Ok(cache) => cache,
                        Err(error) => {
                            let log = format!("Invalid cache configuration: {error}");
                            end_job(&log, JobEnd::failed()).await;
                            retire_job(job.job_id, &workspace, None).await;
                            return;
                        }
                    };
                    let kept = [&job.cache_paths, &job.artifact_paths];
                    let home = rg_process::docker_job::ContainerHome::of_a_job_that_keeps(
                        kept.into_iter().flatten().flatten(),
                    );
                    let cache_notice = rg_process::workspace_archive::CacheNotice::default();
                    let mut cache_was_there = false;
                    if let Some((key, paths)) = &cache {
                        let restored = if job.steps.is_some() {
                            let version = rg_process::kept_files::cache_paths_version(paths);
                            crate::api::restore_cache_versioned(
                                client,
                                server,
                                runner_id,
                                claimed,
                                token,
                                key,
                                &[],
                                &version,
                                false,
                                &workspace,
                                job.archive_most(),
                                &cache_notice,
                            )
                            .await
                            .map(|hit| hit.is_some())
                        } else {
                            restore_cache(
                                client,
                                server,
                                runner_id,
                                claimed,
                                token,
                                key,
                                &workspace,
                                &cache_notice,
                            )
                            .await
                        };
                        match restored {
                            Ok(found) => cache_was_there = found,
                            Err(error) => tracing::warn!(
                                job_id = job.job_id,
                                error = %format!("{error:#}"),
                                "cache restore failed; continuing"
                            ),
                        }
                    }
                    // A containerised job is remembered for the stop path: the docker
                    // client is attached, but dropping it does not
                    // stop what it started, so an interrupted container has to be
                    // removed by name.
                    let container_name = (job.image.is_some() || !job.services.is_empty())
                        .then(|| job_container_name(job.job_id));
                    if let Some(name) = &container_name {
                        remember_live_container(live_container, name.clone());
                    }
                    // For the runner that comes after this one, should it be
                    // killed: a mark of its own on the job, and a file every
                    // process of the job has open.
                    let mark = JobMark::begin(&workspace, container_name.as_deref()).await;
                    let processes = mark.as_ref().map(JobMark::processes);
                    // What a job of steps leaves for the jobs that need it,
                    // sent with its finish.
                    let mut job_outputs = std::collections::BTreeMap::new();
                    // What the job's own actions took between its steps.
                    let mut taken = rg_process::ci_steps::TakenActions::default();
                    // An agent run's job runs only where its network can be
                    // held to the allowlist: a script in a container
                    // (ADR-0001 D8). Any other shape would run it with an
                    // open network, so it is not run at all.
                    let unconfinable = job.egress.is_some()
                        && (job.steps.is_some() || job.image.is_none() || !job.services.is_empty());
                    // The log is shown while the job runs, masked of the job
                    // token here and of the job's secrets on the server
                    // (card_e925c7cedd46). The live view ends before the whole
                    // log is uploaded below.
                    let (live, receiver) = rg_process::live_log::LiveOutput::channel();
                    let printed = live.printed();
                    let job_mask = rg_process::log_mask::LogMask::new(
                        &polled_job_token(job.variables.as_ref())
                            .into_iter()
                            .collect::<Vec<_>>(),
                    );
                    let mut live_log = crate::api::LiveLogUpload::new(
                        client,
                        server,
                        runner_id,
                        claimed,
                        token,
                        receiver.job(),
                    );
                    let timeout_seconds = resolve_polled_timeout(job.job_id, job.timeout);
                    // What the job keeps is packed in the same time.
                    let packing = PackingLimits {
                        most: job.archive_most(),
                        deadline: Deadline::of_a_job(timeout_seconds),
                        liveness_interval,
                    };
                    // What runs the job is on the heap: it is large, and the
                    // futures around it would each hold it on the stack of the
                    // thread that polls them.
                    let run = async {
                        // The live view ends with this block, whichever way the
                        // job goes.
                        let live = live;
                        if unconfinable {
                            (
                                -1,
                                "[plombir-git-runner] this agent run job is not a script in a \
                                 container, so its network could not be held to the run's \
                                 allowlist; it was not started"
                                    .to_string(),
                            )
                        } else if let Some(steps) = &job.steps {
                            let defer_success = job.artifact_name.is_some()
                                || job.actions.iter().any(|action| {
                                    matches!(
                                        action.does,
                                        rg_process::ci_steps::BuiltIn::Artifact { .. }
                                    )
                                });
                            let mut reporter = HttpStepReporter {
                                client,
                                server,
                                runner_id,
                                job: claimed,
                                token,
                                held,
                                defer_success,
                            };
                            let archives = crate::api::HttpActionArchives {
                                client,
                                server,
                                runner_id,
                                job: claimed,
                                token,
                            };
                            let caches = crate::api::HttpCaches {
                                notice: &cache_notice,
                                client,
                                server,
                                runner_id,
                                job: claimed,
                                token,
                                workspace: &workspace,
                                packing,
                            };
                            let artifacts = crate::api::HttpArtifacts {
                                client,
                                server,
                                runner_id,
                                job: claimed,
                                token,
                                workspace: &workspace,
                                archive_max_bytes: job.archive_most(),
                            };
                            let tool_cache = crate::workspace::tool_cache_of(
                                server,
                                job.repository_id,
                                job.tool_cache_ref.as_ref(),
                                job.tool_cache_default_ref.as_deref(),
                                &variables,
                                tool_caches_max_bytes,
                            )
                            .await;
                            let run = Box::pin(rg_process::ci_steps::run_job_steps(
                                steps,
                                &variables,
                                &workspace,
                                job.image.as_deref().map(|image| {
                                    rg_process::ci_steps::StepsImage {
                                        program: std::ffi::OsStr::new("docker"),
                                        name: container_name
                                            .as_deref()
                                            .expect("docker job has a container name"),
                                        image,
                                        limits: job_limits,
                                    }
                                }),
                                container_name.as_deref().map(|owner| {
                                    rg_process::ci_services::ServicesRun {
                                        program: std::ffi::OsStr::new("docker"),
                                        owner,
                                        specs: &job.services,
                                        limits: job_limits,
                                        health_timeout: rg_process::ci_services::HEALTH_TIMEOUT,
                                    }
                                }),
                                &job_mask,
                                &job.needs,
                                &job.outputs,
                                job.secrets.as_ref(),
                                rg_process::ci_steps::JobSupport {
                                    actions: Some(&archives),
                                    built_in: &job.actions,
                                    caches: Some(&caches),
                                    artifacts: Some(&artifacts),
                                    cache_was_there,
                                    event: job.event.as_ref(),
                                    tool_cache: tool_cache.as_ref().map(|cache| cache.path()),
                                    live: Some(&live),
                                    // The server masks with the secrets among
                                    // the variables; which they are is not said.
                                    uncut: None,
                                    home,
                                },
                                &mut reporter,
                            ))
                            .await;
                            job_outputs = run.outputs;
                            taken = run.taken;
                            container_is_gone.store(run.container_is_gone, Ordering::Relaxed);
                            (run.exit_code, run.log)
                        } else {
                            held.begun();
                            let (exit_code, log) = if let Some(img) = &job.image {
                                Box::pin(run_job_docker(
                                    img,
                                    &script_str,
                                    &variables,
                                    &workspace,
                                    container_name
                                        .as_deref()
                                        .expect("docker job has a container name"),
                                    job_limits,
                                    live,
                                    job.egress.as_ref(),
                                    home,
                                ))
                                .await
                            } else {
                                Box::pin(run_job_local(&script_str, &variables, &workspace, live))
                                    .await
                            };
                            // The end of the live view still has to be sent.
                            held.ended(&JobEnd::of(exit_code, Default::default()));
                            (exit_code, log)
                        }
                    };
                    let work = rg_process::work_lock::WorkLock::new(processes.clone(), ());
                    let execution = work.clone().scope(rg_process::with_file_held_by_children(
                        processes,
                        // On the heap: the whole cycle is one future.
                        Box::pin(run),
                    ));
                    let bounded = async {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(timeout_seconds),
                            execution,
                        )
                        .await
                        {
                            Ok(result) => {
                                // Nor is this end told beside a container of the
                                // steps that Docker did not remove.
                                if !container_is_gone.load(Ordering::Relaxed) {
                                    if let Some(name) = &container_name {
                                        container_is_gone.store(
                                            remove_job_container(name, CONTAINER_STOP_PATIENCE)
                                                .await,
                                            Ordering::Relaxed,
                                        );
                                    }
                                }
                                result
                            }
                            Err(_) => {
                                held.ended(&JobEnd::failed());
                                // The end of the job frees its concurrency
                                // group, so it is told once nothing runs.
                                if let Some(name) = &container_name {
                                    container_is_gone.store(
                                        remove_job_container(name, CONTAINER_STOP_PATIENCE).await,
                                        Ordering::Relaxed,
                                    );
                                }
                                if let Some(step) = printed.open_step() {
                                    let log =
                                        mask_polled_job_token(&step.log, job.variables.as_ref());
                                    let ended = serde_json::json!({
                                        "status": "cancelled",
                                        "conclusion": "cancelled",
                                        "log": log,
                                    });
                                    report_step(
                                        client,
                                        server,
                                        runner_id,
                                        claimed,
                                        token,
                                        step.number,
                                        &ended,
                                    )
                                    .await;
                                }
                                let why = rg_process::job_timed_out_message(timeout_seconds);
                                (-1, printed.log_of_stopped(&why))
                            }
                        }
                    };
                    let shown = rg_process::live_log::forward(receiver, &job_mask, &mut live_log);
                    let bounded = beside_its_view(bounded, Box::pin(shown));
                    let owned = while_job_is_owned(bounded, liveness_interval, || {
                        job_liveness(client, server, runner_id, claimed, token)
                    })
                    .await;
                    work.drain().await;

                    // It has run, whatever becomes of its cache. When an
                    // end-of-job artifact still has to be published, defer
                    // marking success until publication finishes so a graceful
                    // stop mid-upload cannot report success without the artifact.
                    let has_end_artifact = job.artifact_name.is_some() || taken.artifact.is_some();
                    let end = owned
                        .as_ref()
                        .map(|(exit_code, _)| JobEnd::of(*exit_code, job_outputs));
                    if let Some(end) = &end {
                        if !(end.exit_code == 0 && has_end_artifact) {
                            held.ended(end);
                        }
                    }

                    // A finished script is asked once more before anything it
                    // built is published: a cancellation that landed after the
                    // last check is still one, and a canceled run's cache is
                    // what the next run would restore. The server refuses those
                    // uploads too; asking first spares packing and sending them.
                    let mut cache_problem = None;
                    let cache = match &taken.cache {
                        Some((key, paths)) => match crate::executor::cache_of(key, paths, &[]) {
                            Ok(cache) => Some(cache),
                            Err(error) => {
                                cache_problem = Some(format!("CI cache was not saved: {error:#}"));
                                None
                            }
                        },
                        None => cache,
                    };
                    let declares_output = cache.is_some()
                        || !taken.caches.is_empty()
                        || job.artifact_name.is_some()
                        || taken.artifact.is_some();
                    let owned = match owned {
                        Some((0, _))
                            if declares_output
                                && job_liveness(client, server, runner_id, claimed, token)
                                    .await
                                    == JobLiveness::Disowned =>
                        {
                            None
                        }
                        owned => owned,
                    };
                    let (Some((exit_code, log)), Some(mut end)) = (owned, end) else {
                        // Dropping the execution killed a local job's process
                        // tree; a container is daemon-owned and goes by name.
                        // The server keeps the job's concurrency group busy
                        // until it hears that the job has stopped, so it hears
                        // of it once the container is gone.
                        held.ended(&JobEnd::failed());
                        if let Some(name) = &container_name {
                            container_is_gone.store(
                                remove_job_container(name, CONTAINER_STOP_PATIENCE).await,
                                Ordering::Relaxed,
                            );
                        }
                        forget_live_container(live_container);
                        // The server already settled the job, so this report
                        // is answered `409` — and the same transaction puts
                        // this runner back to `online`, which is what it is
                        // still sent for.
                        finish_job(client, server, runner_id, claimed, token, "failed", -1).await;
                        if container_is_gone.load(Ordering::Relaxed) {
                            retire_job(job.job_id, &workspace, mark).await;
                        }
                        println!(
                            "  ✗ job #{} was canceled on the server — stopped, nothing published",
                            job.job_id
                        );
                        return;
                    };
                    forget_live_container(live_container);

                    let mut log = match &of_label {
                        Some(said) => format!("[plombir-git-runner] {said}\n{log}"),
                        None => log,
                    };
                    if exit_code == 0 {
                        if let Some(problem) = &cache_problem {
                            if !log.is_empty() {
                                log.push('\n');
                            }
                            log.push_str(problem);
                        }
                        // Artifacts are published only for a job that succeeded: a
                        // failed run's output is a partial build, and publishing it
                        // under the name a green run uses hands whoever downloads
                        // it something broken with nothing saying so.
                        //
                        // What went wrong goes into the job log rather than only
                        // this runner's, because the person who has to act on a
                        // missing artifact is reading the pipeline, not this
                        // process's stderr.
                        let unpublished = publish_job_artifact(
                            client,
                            server,
                            runner_id,
                            token,
                            &job,
                            taken.artifact,
                            &workspace,
                            packing,
                        )
                        .await;
                        if let Some(unpublished) = unpublished {
                            if !log.is_empty() {
                                log.push('\n');
                            }
                            log.push_str(&unpublished.said);
                            if unpublished.fails_the_job {
                                end = JobEnd::of(1, end.outputs);
                            }
                        }
                        if has_end_artifact {
                            held.ended(&end);
                        }
                        // A failed job saves no cache.
                        if let Some((key, paths)) = cache.as_ref().filter(|_| end.exit_code == 0) {
                            let saved = if job.steps.is_some() {
                                let version = rg_process::kept_files::cache_paths_version(paths);
                                save_cache_versioned(
                                    client,
                                    server,
                                    runner_id,
                                    claimed,
                                    token,
                                    key,
                                    paths,
                                    &version,
                                    &workspace,
                                    packing,
                                    &cache_notice,
                                )
                                .await
                            } else {
                                save_cache(
                                    client,
                                    server,
                                    runner_id,
                                    claimed,
                                    token,
                                    key,
                                    paths,
                                    &workspace,
                                    packing,
                                    &cache_notice,
                                )
                                .await
                            };
                            if let Err(error) = saved {
                                let unsaved = unsaved_cache(job.job_id, key, &error);
                                if !log.is_empty() {
                                    log.push('\n');
                                }
                                log.push_str(&unsaved.said);
                                if unsaved.fails_the_job {
                                    end = JobEnd::of(1, end.outputs);
                                    held.ended(&end);
                                }
                            }
                        }
                        if end.exit_code == 0 && !taken.caches.is_empty() {
                            let http = crate::api::HttpCaches {
                                notice: &cache_notice,
                                client,
                                server,
                                runner_id,
                                job: claimed,
                                token,
                                workspace: &workspace,
                                packing,
                            };
                            for (key, error) in http.save_pending(&taken.caches).await {
                                let unsaved = unsaved_cache(job.job_id, key, &error);
                                if !log.is_empty() {
                                    log.push('\n');
                                }
                                log.push_str(&unsaved.said);
                                if unsaved.fails_the_job {
                                    end = JobEnd::of(1, end.outputs);
                                    held.ended(&end);
                                    break;
                                }
                            }
                        }
                    }

                    // Upload the log, then finish.
                    if let Some(warning) = cache_notice.warning() {
                        log.push_str(&format!("\n{warning}\n"));
                    }
                    let log = mask_polled_job_token(&log, job.variables.as_ref());
                    let (status, exit_code) = (end.status, end.exit_code);
                    end_job(&log, end).await;

                    if container_is_gone.load(Ordering::Relaxed) {
                        retire_job(job.job_id, &workspace, mark).await;
                    }

                    println!("  ✓ {} (exit={})", status, exit_code);
                }
                Ok(None) => {
                    // No job available (the long poll timed out) — poll again.
                }
                Err(e) => {
                    tracing::error!("Poll error: {}", e);
                    // Spread reconnects from runners that saw the same outage:
                    // a fixed five-second retry synchronizes every process on
                    // the host and can stampede a server as it comes back.
                    let nonce = uuid::Uuid::new_v4();
                    let jitter = u16::from_le_bytes([nonce.as_bytes()[0], nonce.as_bytes()[1]]);
                    let delay = std::time::Duration::from_millis(4_000 + u64::from(jitter % 2_001));
                    tokio::time::sleep(delay).await;
                }
            }
        };
        tokio::select! {
            // Biased so a stop request that arrives together with a finished
            // cycle is not passed over in favour of starting one more job.
            biased;
            () = &mut shutdown => break,
            () = cycle => {
                // Over, or given up on: either way not this runner's any more.
                held.release();
                nothing_abandoned &= container_is_gone.load(Ordering::Relaxed);
            }
        }
    }

    heartbeat.abort();
    let stopped = match forget_live_container(live_container) {
        Some(name) => remove_job_container(&name, CONTAINER_REMOVAL_TIMEOUT).await,
        None => true,
    };
    println!("Runner {runner_id} stopping — telling the server what became of its work");
    // Nothing is said of a job whose container may be at work: the server ends it
    // as lost and frees its concurrency group by itself, and the next runner here
    // removes the container before it asks for work.
    let mut unstarted = None;
    let mut nothing_left_open =
        stopped && nothing_abandoned && every_end_was_taken.load(Ordering::Relaxed);
    match held.release().filter(|_| stopped) {
        Some((job, Progress::Preparing)) => unstarted = Some(job),
        // As on GitHub: whether it may run again, a person decides.
        Some((job, Progress::Begun)) => {
            append_log_before_exit(client, server, runner_id, job, token, INTERRUPTED_NOTICE).await;
            nothing_left_open &=
                report_end_before_exit(client, server, runner_id, job, token, &JobEnd::failed())
                    .await;
        }
        Some((job, Progress::Ended(end))) => {
            nothing_left_open &=
                report_end_before_exit(client, server, runner_id, job, token, &end).await;
        }
        None => {}
    }
    // An older server does not read the names: it puts every job it still has
    // running here back in the queue, for another runner to start beside this
    // one's container. Without a word it finds out by itself, a minute or two
    // later (W13B-R3).
    if nothing_left_open || server_reads_names.load(Ordering::Relaxed) {
        deregister_runner(client, server, runner_id, token, unstarted).await;
    } else {
        tracing::warn!(
            runner_id,
            "leaving without telling the server: a job may still be open there, and a server older \
             than runner protocol 9 would hand it to another runner at once"
        );
    }
}

#[cfg(test)]
mod redirect_tests {
    use super::{
        build_runner_client, cmd_register, cmd_run, require_confidential_runner_server,
        RegisterCommand, RunCommand,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_headers(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn write_response(stream: &mut TcpStream, status: &str, headers: &str) {
        let response =
            format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum OriginChange {
        Scheme,
        Host,
        Port,
    }

    async fn assert_origin_change_is_stopped(
        client: &reqwest::Client,
        expected_authorization: &str,
        change: OriginChange,
    ) {
        let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_address = source.local_addr().unwrap();
        let sink = if matches!(change, OriginChange::Port) {
            Some(TcpListener::bind("127.0.0.1:0").await.unwrap())
        } else {
            None
        };
        let sink_address = sink.as_ref().map(|listener| listener.local_addr().unwrap());
        let location = match change {
            OriginChange::Scheme => {
                format!("https://127.0.0.1:{}/changed-scheme", source_address.port())
            }
            OriginChange::Host => {
                format!("http://127.0.0.1:{}/changed-host", source_address.port())
            }
            OriginChange::Port => format!("http://{}/changed-port", sink_address.unwrap()),
        };
        let initial_host = if matches!(change, OriginChange::Host) {
            "localhost"
        } else {
            "127.0.0.1"
        };
        let initial_url = format!("http://{initial_host}:{}/start", source_address.port());

        let sink_task = sink.map(|sink| {
            tokio::spawn(async move {
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(1), sink.accept()).await,
                    Ok(Ok(_))
                )
            })
        });
        let source_task = tokio::spawn(async move {
            let (mut first, _) = source.accept().await.unwrap();
            let first_request = read_headers(&mut first).await;
            write_response(
                &mut first,
                "302 Found",
                &format!("Location: {location}\r\n"),
            )
            .await;
            let same_listener_followed = if matches!(change, OriginChange::Port) {
                false
            } else {
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(1), source.accept()).await,
                    Ok(Ok(_))
                )
            };
            (first_request, same_listener_followed)
        });

        let response = client
            .get(initial_url)
            .header("Authorization", "Bearer runner-token")
            .send()
            .await
            .expect("the cross-origin redirect must be returned, not followed");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);

        let (first_request, same_listener_followed) = source_task.await.unwrap();
        assert!(
            first_request
                .to_ascii_lowercase()
                .contains(expected_authorization),
            "baseline request did not carry its credential: {first_request}"
        );
        let separate_sink_followed = match sink_task {
            Some(task) => task.await.unwrap(),
            None => false,
        };
        assert!(
            !same_listener_followed && !separate_sink_followed,
            "{change:?}-changing destination was contacted"
        );
    }

    #[tokio::test]
    async fn runner_client_stops_every_origin_change_before_sending_the_token() {
        let client = build_runner_client();
        for change in [OriginChange::Scheme, OriginChange::Host, OriginChange::Port] {
            assert_origin_change_is_stopped(&client, "authorization: bearer runner-token", change)
                .await;
        }
    }

    #[tokio::test]
    async fn runner_client_keeps_same_origin_redirects_and_the_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let first_request = read_headers(&mut first).await;
            write_response(
                &mut first,
                "302 Found",
                &format!("Location: http://{address}/renamed\r\n"),
            )
            .await;
            let (mut second, _) = listener.accept().await.unwrap();
            let second_request = read_headers(&mut second).await;
            write_response(&mut second, "204 No Content", "").await;
            (first_request, second_request)
        });

        let response = build_runner_client()
            .get(format!("http://{address}/start"))
            .bearer_auth("runner-token")
            .send()
            .await
            .expect("same-origin redirect");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

        let (first, second) = server.await.unwrap();
        for request in [first, second] {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer runner-token"),
                "same-origin request lost the runner token: {request}"
            );
        }
    }

    fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        probe.connect("192.0.2.1:9").unwrap();
        let std::net::IpAddr::V4(ip) = probe.local_addr().unwrap().ip() else {
            panic!("the test host has no routable IPv4 address");
        };
        assert!(!ip.is_loopback(), "test address must exercise remote HTTP");
        ip
    }

    #[test]
    fn runner_transport_policy_keeps_loopback_http_and_remote_https() {
        for server in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://forge.example.com",
        ] {
            require_confidential_runner_server(server, false)
                .unwrap_or_else(|error| panic!("{server} should be accepted: {error:#}"));
        }
    }

    async fn registration_sink(
        listener: TcpListener,
        timeout: std::time::Duration,
    ) -> Option<String> {
        let Ok(Ok((stream, _))) = tokio::time::timeout(timeout, listener.accept()).await else {
            return None;
        };
        Some(answer_registration(stream).await)
    }

    async fn answer_registration(mut stream: TcpStream) -> String {
        let request = read_headers(&mut stream).await;
        let body = r#"{"id":7,"token":"runner-token"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    }

    #[tokio::test]
    async fn remote_plaintext_is_refused_before_registration_reaches_a_live_sink() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let server = format!(
            "http://{}:{}",
            local_non_loopback_ipv4(),
            listener.local_addr().unwrap().port()
        );
        let sink = tokio::spawn(registration_sink(
            listener,
            std::time::Duration::from_millis(500),
        ));
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("runner.toml");

        let error = cmd_register(RegisterCommand {
            server: Some(server),
            allow_insecure_http: false,
            repository: Some("owner/project".to_string()),
            name: Some("builder".to_string()),
            labels: None,
            label: Vec::new(),
            save: false,
            auth_token: Some("admin-token".to_string()),
            config: config.to_string_lossy().into_owned(),
        })
        .await
        .expect_err("remote HTTP registration must fail closed");
        assert!(format!("{error:#}").contains("--allow-insecure-http"));
        assert!(
            sink.await.unwrap().is_none(),
            "the refused runner registration origin received a request"
        );
    }

    #[tokio::test]
    async fn remote_plaintext_is_refused_before_existing_runner_polling_starts() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let server = format!(
            "http://{}:{}",
            local_non_loopback_ipv4(),
            listener.local_addr().unwrap().port()
        );
        let sink = tokio::spawn(registration_sink(
            listener,
            std::time::Duration::from_millis(500),
        ));
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("runner.toml");

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            cmd_run(RunCommand {
                server: Some(server),
                allow_insecure_http: false,
                repository: Some("owner/project".to_string()),
                name: Some("builder".to_string()),
                labels: None,
                label: Vec::new(),
                token: Some("runner-token".to_string()),
                runner_id: Some(7),
                auth_token: None,
                job_memory: None,
                job_cpus: None,
                job_pids: None,
                tool_cache_max_mb: None,
                containers_only: false,
                config: config.to_string_lossy().into_owned(),
            }),
        )
        .await;
        let error = result
            .expect("transport refusal must precede the runner loop")
            .expect_err("remote HTTP polling must fail closed");
        assert!(format!("{error:#}").contains("--allow-insecure-http"));
        assert!(
            sink.await.unwrap().is_none(),
            "the refused runner polling origin received a request"
        );
    }

    #[tokio::test]
    async fn explicit_runner_plaintext_opt_in_sends_the_admin_token_to_its_origin() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let server = format!(
            "http://{}:{}",
            local_non_loopback_ipv4(),
            listener.local_addr().unwrap().port()
        );
        let sink = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            answer_registration(stream).await
        });
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("runner.toml");

        cmd_register(RegisterCommand {
            server: Some(server),
            allow_insecure_http: true,
            repository: Some("owner/project".to_string()),
            name: Some("builder".to_string()),
            labels: None,
            label: Vec::new(),
            save: false,
            auth_token: Some("admin-token".to_string()),
            config: config.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
        // The registration is over by now, so this waits for nothing still to come.
        let request = tokio::time::timeout(std::time::Duration::from_secs(30), sink)
            .await
            .expect("opted-in registration did not reach its configured origin")
            .unwrap()
            .to_ascii_lowercase();
        assert!(request.contains("authorization: bearer admin-token"));
    }
}
