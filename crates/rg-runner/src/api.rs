//! HTTP client calls against the Plombir Git server's runner API
//! (registration, job polling, heartbeats, workspace/cache/artifact transfer,
//! status).

use std::path::PathBuf;

use anyhow::{Context, Result};
pub use rg_process::claimed_job::ClaimedJob;
use rg_process::claimed_job::{
    format_held_jobs, CONTAINERS_ONLY_HEADER, HELD_JOBS_HEADER, JOB_ATTEMPT_HEADER,
};
use rg_process::label_images::IMAGE_LABELS_HEADER;
use rg_process::packing::{Deadline, Stop, StopOnDrop};
use rg_process::workspace_archive::CacheNotice;

use crate::workspace::{
    cache_archive_path, cache_download_spool_path, job_workspace_path,
    workspace_download_spool_path,
};

/// A request a runner makes about one job.
trait AboutJob {
    /// Authenticate the request, and say which attempt of the job it is for.
    fn about(self, job: ClaimedJob, token: &str) -> Self;
}

impl AboutJob for reqwest::RequestBuilder {
    fn about(self, job: ClaimedJob, token: &str) -> Self {
        let request = self.bearer_auth(token);
        match job.attempt {
            Some(attempt) => request.header(JOB_ATTEMPT_HEADER, attempt.to_string()),
            None => request,
        }
    }
}

/// Register a runner with the server.
pub async fn register_runner(
    client: &reqwest::Client,
    server: &str,
    repository: &str,
    name: &str,
    labels: &[String],
    auth_token: &str,
) -> Result<(i64, String)> {
    let resp = client
        .post(format!("{}/api/v1/runners/register", server))
        .bearer_auth(auth_token)
        .json(&serde_json::json!({
            "repository": repository,
            "name": name,
            "labels": labels,
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        }))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Registration failed ({}): {}", status, body);
    }

    let data: serde_json::Value = resp.json().await?;
    let runner_id = data["id"].as_i64().context("missing id in response")?;
    let token = data["token"]
        .as_str()
        .context("missing token in response")?
        .to_string();

    Ok((runner_id, token))
}

/// Poll for a pending job (long-polling with 30s timeout). With
/// `containers_only` for one that names an image or asks for a label of `images`; a
/// server that does not know the headers may still answer with another, or keep such
/// a one back.
pub async fn poll_job(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    token: &str,
    containers_only: bool,
    images: &rg_process::label_images::LabelImages,
) -> Result<Option<PollJobResponse>> {
    let mut request = client
        .get(format!(
            "{}/api/v1/runners/{}/jobs/poll?timeout=30",
            server, runner_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        // This runner runs a job's steps one by one and reports each; without
        // the header the server never hands it a job of steps.
        .header(
            rg_process::ci_steps::RUNNER_PROTOCOL_HEADER,
            rg_process::ci_steps::RUNNER_PROTOCOL.to_string(),
        )
        // It runs one job at a time and asks for the next when that one is over.
        .header(HELD_JOBS_HEADER, format_held_jobs(&[]));
    if containers_only {
        request = request.header(CONTAINERS_ONLY_HEADER, "true");
        if !images.is_empty() {
            request = request.header(IMAGE_LABELS_HEADER, images.header());
        }
    }
    let resp = request.send().await?;

    match resp.status() {
        s if s == reqwest::StatusCode::NO_CONTENT => Ok(None),
        s if s.is_success() => {
            let job: PollJobResponse = resp.json().await?;
            Ok(Some(job))
        }
        s => {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Poll failed ({}): {}", s, body);
        }
    }
}

#[derive(serde::Deserialize)]
pub struct PollJobResponse {
    pub(crate) job_id: i64,
    /// Which hand-out of the job this is; `None` from a server that does not
    /// count them.
    #[serde(default)]
    pub(crate) attempt: Option<i64>,
    pub(crate) name: String,
    pub(crate) script: Vec<String>,
    pub(crate) image: Option<String>,
    /// The labels the job asks for; `None` from a server that does not say.
    #[serde(default)]
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) variables: Option<serde_json::Value>,
    pub(crate) cache_key: Option<String>,
    pub(crate) cache_paths: Option<Vec<String>>,
    pub(crate) artifact_name: Option<String>,
    pub(crate) artifact_paths: Option<Vec<String>>,
    #[allow(dead_code)]
    pub(crate) timeout: i64,
    /// The job's steps, for a job translated from an Actions workflow; `None`
    /// for a native job, whose `script` runs as one program.
    #[serde(default)]
    pub(crate) steps: Option<Vec<rg_process::ci_steps::StepSpec>>,
    /// What the jobs this one needs left, by the id its expressions use.
    #[serde(default)]
    pub(crate) needs: std::collections::BTreeMap<String, rg_process::ci_steps::NeededJob>,
    /// The job's `outputs:` templates, resolved after its last step.
    #[serde(default)]
    pub(crate) outputs: std::collections::BTreeMap<String, String>,
    /// The job's `services:`, started before its first step.
    #[serde(default)]
    pub(crate) services: Vec<rg_process::ci_services::ServiceSpec>,
    /// Which of `variables` are the secrets the job names, of which each step
    /// gets only its own; `None` for a job that does not scope them.
    #[serde(default)]
    pub(crate) secrets: Option<std::collections::BTreeSet<String>>,
    /// For an agent run's job: whom it may reach, through the egress proxy
    /// this runner starts beside it (ADR-0001 D8).
    #[serde(default)]
    pub(crate) egress: Option<rg_process::egress::EgressPolicy>,
    /// The caches and the artifact whose `if:` this runner answers, between the
    /// steps.
    #[serde(default)]
    pub(crate) actions: Vec<rg_process::ci_steps::BuiltInAction>,
    /// The ref whose tool cache the job uses, `Some(None)` when it keeps none;
    /// `None` from a server that does not say.
    #[serde(default, deserialize_with = "said")]
    pub(crate) tool_cache_ref: Option<Option<String>>,
    /// Whose tool cache that is; `None` from a server that does not say.
    #[serde(default)]
    pub(crate) repository_id: Option<i64>,
    /// The ref of the default branch, whose tools a new tool cache begins with;
    /// `None` from a server that does not say, and for a job that keeps none.
    #[serde(default)]
    pub(crate) tool_cache_default_ref: Option<String>,
    /// `[ci].archive_max_mb` of the server in bytes, `Some(None)` when it has no
    /// limit; `None` from a server that does not say.
    #[serde(default, deserialize_with = "said")]
    pub(crate) archive_max_bytes: Option<Option<u64>>,
    /// The JSON event payload written to `$GITHUB_EVENT_PATH` (`event.json`).
    #[serde(default)]
    pub(crate) event: Option<serde_json::Value>,
}

/// A field that is there, `null` or not.
fn said<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl PollJobResponse {
    pub(crate) fn claimed(&self) -> ClaimedJob {
        ClaimedJob {
            id: self.job_id,
            attempt: self.attempt,
        }
    }

    /// The bytes one archive of a cache or of an artifact may have; `None` is no
    /// limit.
    pub(crate) fn archive_most(&self) -> Option<u64> {
        self.archive_max_bytes
            .unwrap_or(Some(UNSAID_ARCHIVE_MAX_BYTES))
    }
}

/// Per-request timeout for the heartbeat call.
///
/// The shared client sets only a `connect_timeout` (so long-poll / large
/// transfers aren't cut). A heartbeat is a trivial POST that must never stall
/// the 30s heartbeat loop, so it gets its own short whole-request timeout to
/// survive a server that completes the handshake but then hangs the response.
const HEARTBEAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Per-request timeout for the deregistration call.
///
/// Deregistration only ever runs while the process is stopping, and a stop is
/// on a stopwatch: `docker compose down` (and systemd) send `SIGTERM` and follow
/// it with `SIGKILL` after a grace period. Waiting on a hung server past that
/// budget does not make the stop graceful, it makes it the same abrupt stop with
/// a pause in front — so this call gets a short whole-request timeout of its
/// own, like the heartbeat.
const DEREGISTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// A fire-and-forget report from the runner to the server.
///
/// These calls must not abort the runner — it has a job in hand and the server
/// is the unreliable party — but discarding the outcome hides *both* halves of a
/// failure: the transport error and a non-2xx answer (expired token, deleted
/// runner, 413 on an oversized log). What the operator sees instead is a job
/// stuck in `running`, an empty log, or a runner that went `offline` while it
/// kept building. Each report therefore carries the consequence of losing it,
/// and that consequence goes into the warning.
#[derive(Clone, Copy)]
struct Report {
    /// Short call name, used as the subject of the log line.
    call: &'static str,
    /// What the operator silently loses when this report never lands.
    consequence: &'static str,
}

const HEARTBEAT_REPORT: Report = Report {
    call: "heartbeat",
    consequence: "the server will mark this runner offline while it keeps running jobs",
};

const DEREGISTER_REPORT: Report = Report {
    call: "runner deregistration",
    consequence: "the runner stays in the pool until its heartbeat expires, and a job it had not \
                  begun goes back to the queue only then",
};

const START_JOB_REPORT: Report = Report {
    call: "job start",
    consequence: "the job is not executed until the server confirms it",
};

const UPLOAD_LOG_REPORT: Report = Report {
    call: "job log upload",
    consequence: "the job output is lost — the job page will show no log at all",
};

const INTERRUPTION_REPORT: Report = Report {
    call: "reason of the interruption",
    consequence: "the job's log does not say that the job failed because its runner was stopped",
};

const LIVE_LOG_REPORT: Report = Report {
    call: "live job log",
    consequence:
        "the job page stops showing the log live; the whole log still arrives when the job ends",
};

const STEP_REPORT: Report = Report {
    call: "job step report",
    consequence: "the job page shows the step in its previous state; the job log still carries it",
};

const FINISH_JOB_REPORT: Report = Report {
    call: "job finish",
    consequence: "the server ends the job as lost by its runner, whatever its result was",
};

/// How long the end of a job is reported before this runner gives up on the
/// server and asks it for other work. Nobody but this process knows how the job
/// ended, and a server is down for minutes when it is upgraded.
const FINISH_JOB_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const FINISH_JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the whole log is sent before the end of the job is reported without
/// it: what was shown live is still there then. Sent as a replace operation, so
/// repeating it after an ambiguous failure cannot append the same output twice.
const LOG_UPLOAD_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const LOG_UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Attempts for a report the job itself waits for: a step, and a live log piece
/// once the job is over.
const PROGRESS_ATTEMPTS: u32 = 3;

/// The longest pause before a live log piece is sent again while the job goes on:
/// how long after a restart of its server the page learns what became of the log.
const LIVE_LOG_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// The pause before a report is sent again, doubled each time up to the longest.
const REPORT_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
const REPORT_RETRY_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Longest response body echoed into a warning, in characters. A 5xx from a
/// reverse proxy can be a full HTML page; the first few hundred characters
/// identify it without flooding the runner's log.
const MAX_LOGGED_BODY: usize = 512;

/// Why a fire-and-forget call did not land.
struct SendFailure {
    /// What the server answered, if it did.
    status: Option<reqwest::StatusCode>,
    /// Human-readable cause: transport error chain, or status + response body.
    detail: String,
    /// Whether repeating the call could plausibly succeed. Transport errors,
    /// 5xx, a timeout and a rate limit are transient; any other 4xx (expired
    /// token, unknown runner, oversized log) answers the same way no matter how
    /// often it is asked.
    retryable: bool,
}

/// Flatten an error and its `source` chain into a single line.
///
/// `reqwest::Error`'s own `Display` is deliberately generic ("error sending
/// request for url (…)"); the actionable reason — connection refused, DNS
/// failure, TLS handshake rejected — lives one or two `source()` hops down.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    chain
}

/// Trim a response body down to something safe to put in a log line.
fn body_excerpt(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return "<empty body>".to_string();
    }
    let mut excerpt: String = body.chars().take(MAX_LOGGED_BODY).collect();
    if excerpt.len() < body.len() {
        excerpt.push_str("… (truncated)");
    }
    excerpt
}

impl SendFailure {
    async fn answered(response: reqwest::Response) -> Self {
        let status = response.status();
        // Read the body before formatting: `text()` consumes the response.
        let body = response.text().await.unwrap_or_default();
        Self {
            status: Some(status),
            detail: format!("server answered {status}: {}", body_excerpt(&body)),
            retryable: status.is_server_error() || matches!(status.as_u16(), 408 | 429),
        }
    }

    fn unanswered(error: &reqwest::Error) -> Self {
        Self {
            status: None,
            detail: format!("transport error: {}", error_chain(error)),
            retryable: true,
        }
    }
}

/// Perform a request and describe why it failed, or `None` when it landed.
async fn describe_send_failure(request: reqwest::RequestBuilder) -> Option<SendFailure> {
    match request.send().await {
        Ok(response) if response.status().is_success() => None,
        Ok(response) => Some(SendFailure::answered(response).await),
        Err(error) => Some(SendFailure::unanswered(&error)),
    }
}

/// Send a report about a job until the server takes it or refuses it, for as
/// long as `patience`; why it did not land, if it did not.
async fn deliver(
    report: Report,
    runner_id: i64,
    job_id: i64,
    patience: std::time::Duration,
    request: impl Fn() -> reqwest::RequestBuilder,
) -> Result<(), SendFailure> {
    let give_up = tokio::time::Instant::now() + patience;
    let mut backoff = REPORT_RETRY_BACKOFF;
    loop {
        let Some(failure) = describe_send_failure(request()).await else {
            return Ok(());
        };
        if !failure.retryable || tokio::time::Instant::now() + backoff > give_up {
            return Err(failure);
        }
        tracing::warn!(
            runner_id,
            job_id,
            "{} report failed: {}; retrying in {:?}",
            report.call,
            failure.detail,
            backoff
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(REPORT_RETRY_BACKOFF_MAX);
    }
}

/// Log a lost report at warn level, naming the runner, the job and the
/// consequence. Never propagates — the caller stays fail-soft by design.
fn warn_report_lost(report: Report, runner_id: i64, job_id: Option<i64>, failure: &SendFailure) {
    match job_id {
        Some(job_id) => tracing::warn!(
            runner_id,
            job_id,
            "{} report failed: {}; {}",
            report.call,
            failure.detail,
            report.consequence
        ),
        None => tracing::warn!(
            runner_id,
            "{} report failed: {}; {}",
            report.call,
            failure.detail,
            report.consequence
        ),
    }
}

/// Send a fire-and-forget report, logging (never propagating) a failure.
async fn send_report(
    request: reqwest::RequestBuilder,
    report: Report,
    runner_id: i64,
    job_id: Option<i64>,
) {
    if let Some(failure) = describe_send_failure(request).await {
        warn_report_lost(report, runner_id, job_id, &failure);
    }
}

/// Send a heartbeat to keep the runner marked as online, and the job it holds
/// from being taken for lost.
pub async fn send_heartbeat(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    token: &str,
    held: Option<ClaimedJob>,
) {
    let request = client
        .post(format!("{}/api/v1/runners/{}/heartbeat", server, runner_id))
        .bearer_auth(token)
        .header(HELD_JOBS_HEADER, format_held_jobs(held.as_slice()))
        .timeout(HEARTBEAT_TIMEOUT);
    send_report(request, HEARTBEAT_REPORT, runner_id, None).await;
}

/// Announce that this runner is stopping: the server hands `held`, the job it had
/// not begun, back to the pool and marks the runner `offline`, as one transaction
/// (`runner_ops::stop_runner_holding`). The registration survives — the same token in
/// the same config is accepted when the process comes back; only an
/// administrator's `DELETE /admin/runners/{id}` revokes it.
///
/// Fire-and-forget like the other reports, and for the stronger of the usual
/// reasons: the process is already on its way out, so there is nothing left for
/// an error to abort. What the operator loses when it does not land is the whole
/// point of the call — the job waits out the stuck-job sweep and the runner
/// waits out its heartbeat, which is exactly the state a planned restart used to
/// leave behind.
pub async fn deregister_runner(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    token: &str,
    held: Option<ClaimedJob>,
) {
    let request = client
        .post(format!(
            "{}/api/v1/runners/{}/deregister",
            server, runner_id
        ))
        .bearer_auth(token)
        .header(HELD_JOBS_HEADER, format_held_jobs(held.as_slice()))
        .timeout(DEREGISTER_TIMEOUT);
    send_report(request, DEREGISTER_REPORT, runner_id, None).await;
}

/// Whether an answer from the server says the job is no longer this runner's.
///
/// `409` is the server settling it (canceled, or finished by somebody else);
/// `404` is a job no longer assigned here — reclaimed and handed to another
/// runner, or gone with its repository; `401` / `403` / `410` are a runner the
/// server no longer recognises, whose begun job an admin deletion has ended.
/// In every one of them carrying on executes work whose result the
/// server will refuse, while somebody else may already be running it.
fn disowns_the_job(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 404 | 409 | 410)
}

/// What the server said to [`start_job`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStart {
    /// The job is `running` on this runner.
    Started,
    /// The server refused: the job settled (a cancellation, usually) or is no
    /// longer this runner's. It must not be executed.
    Refused,
    /// No answer that decides it — a transport error or a `5xx`. The job must
    /// not be executed yet: a start that did not land leaves it `assigned`, and
    /// the server may hand an assigned job to somebody else. Asking again is
    /// safe, a repeated start changes nothing.
    Unconfirmed,
}

/// Notify the server that job execution has started, and hear whether it may.
///
/// The server already answered `409` to a job that settled before its runner
/// picked it up, but this call was fire-and-forget and the runner executed the
/// job anyway — a canceled deploy ran to completion (card_a0377b61860e).
pub async fn start_job(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
) -> JobStart {
    let job = job.into();
    let job_id = job.id;
    let request = client
        .post(format!(
            "{}/api/v1/runners/{}/jobs/{}/start",
            server, runner_id, job_id
        ))
        .about(job, token)
        .timeout(START_JOB_TIMEOUT);
    match request.send().await {
        Ok(response) if response.status().is_success() => JobStart::Started,
        Ok(response) if disowns_the_job(response.status()) => {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            tracing::info!(
                runner_id,
                job_id,
                "the server refused to start the job ({status}: {}); not executing it",
                body_excerpt(&body)
            );
            JobStart::Refused
        }
        Ok(response) => {
            let failure = SendFailure::answered(response).await;
            warn_report_lost(START_JOB_REPORT, runner_id, Some(job_id), &failure);
            JobStart::Unconfirmed
        }
        Err(error) => {
            let failure = SendFailure::unanswered(&error);
            warn_report_lost(START_JOB_REPORT, runner_id, Some(job_id), &failure);
            JobStart::Unconfirmed
        }
    }
}

const START_JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a start is asked for before the job is left alone. Longer than a
/// server takes to restart, shorter than the ten minutes after which it puts a
/// job nobody started back in the queue.
const START_JOB_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const START_JOB_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(10);

/// [`start_job`] until the server decides: whether the job is to be executed.
pub(crate) async fn confirm_start(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
) -> bool {
    let give_up = tokio::time::Instant::now() + START_JOB_PATIENCE;
    let mut backoff = REPORT_RETRY_BACKOFF;
    loop {
        match start_job(client, server, runner_id, job, token).await {
            JobStart::Started => return true,
            JobStart::Refused => return false,
            JobStart::Unconfirmed if tokio::time::Instant::now() + backoff > give_up => {
                return false;
            }
            JobStart::Unconfirmed => {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(START_JOB_BACKOFF_MAX);
            }
        }
    }
}

/// Whether the job this runner is executing is still its to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobLiveness {
    /// Still active work on this runner.
    Active,
    /// Canceled, settled, or no longer this runner's: stop executing it and
    /// publish nothing for it.
    Disowned,
    /// No deciding answer. Not a cancellation — a server restarting must not
    /// kill every build in flight; the next check asks again.
    Unknown,
}

/// Per-request timeout for [`job_liveness`]: the same reasoning, and the same
/// number, as the heartbeat's.
const JOB_STATUS_TIMEOUT: std::time::Duration = HEARTBEAT_TIMEOUT;

#[derive(serde::Deserialize)]
struct JobStatusBody {
    active: bool,
}

/// Ask the server whether `job_id` is still this runner's to run.
///
/// Asked on a period while the job executes and once more before its cache or
/// artifact is published — the only way a cancellation, which is a write on the
/// server, reaches work running on another machine (card_a0377b61860e).
pub async fn job_liveness(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
) -> JobLiveness {
    let job = job.into();
    let job_id = job.id;
    let request = client
        .get(format!(
            "{}/api/v1/runners/{}/jobs/{}/status",
            server, runner_id, job_id
        ))
        .about(job, token)
        .timeout(JOB_STATUS_TIMEOUT);
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            match response.json::<JobStatusBody>().await {
                Ok(JobStatusBody { active: true }) => JobLiveness::Active,
                Ok(JobStatusBody { active: false }) => JobLiveness::Disowned,
                Err(error) => {
                    tracing::warn!(
                        runner_id,
                        job_id,
                        "job status answer could not be read: {}; carrying on",
                        error_chain(&error)
                    );
                    JobLiveness::Unknown
                }
            }
        }
        Ok(response) if disowns_the_job(response.status()) => JobLiveness::Disowned,
        Ok(response) => {
            tracing::warn!(
                runner_id,
                job_id,
                "job status check answered {}; carrying on",
                response.status()
            );
            JobLiveness::Unknown
        }
        Err(error) => {
            tracing::warn!(
                runner_id,
                job_id,
                "job status check failed: {}; carrying on",
                error_chain(&error)
            );
            JobLiveness::Unknown
        }
    }
}

/// The most one log upload may carry.
///
/// The server declares the same ceiling on `POST
/// /api/v1/runners/{id}/jobs/{job_id}/log` (`api::runners::JOB_LOG_MAX_BYTES`);
/// `ci_job_log_boundary_tests` drives this very function against the live
/// router, which is the only place both halves of that agreement exist.
const LOG_UPLOAD_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Room reserved inside [`LOG_UPLOAD_MAX_BYTES`] for the truncation notice, so
/// the shortened upload still fits under the ceiling that caused it.
const TRUNCATION_NOTICE_BUDGET: usize = 256;

/// Shorten `log` to what one upload may carry, keeping the tail and saying so.
///
/// The alternative is to send the whole thing and let the server refuse it: the
/// job then finishes with an empty log, which reads in the UI as "this build
/// printed nothing" rather than "the log did not fit". The tail is the half
/// kept because that is where a failing command's error and the artifact notice
/// this runner appends both live.
///
/// The server masks what arrives, and finds a secret only whole. Which of the
/// job's `variables` are secrets it does not say, so the tail begins inside the
/// value of none of them.
fn trim_log_for_upload<'a>(
    log: &'a str,
    variables: Option<&serde_json::Value>,
) -> std::borrow::Cow<'a, str> {
    if log.len() <= LOG_UPLOAD_MAX_BYTES {
        return std::borrow::Cow::Borrowed(log);
    }

    let cut = log.len() - (LOG_UPLOAD_MAX_BYTES - TRUNCATION_NOTICE_BUDGET);
    let cut = rg_process::log_cut::Uncut::of_variables(&crate::executor::job_variables(variables))
        .start_at(log.as_bytes(), cut);
    let notice = format!(
        "[plombir-git-runner] log truncated: {cut} of {} bytes dropped, the tail follows\n",
        log.len()
    );
    debug_assert!(
        notice.len() <= TRUNCATION_NOTICE_BUDGET,
        "the notice must fit the room reserved for it, or the trimmed log is over the ceiling again"
    );

    let mut trimmed = String::with_capacity(notice.len() + log.len() - cut);
    trimmed.push_str(&notice);
    trimmed.push_str(&log[cut..]);
    std::borrow::Cow::Owned(trimmed)
}

/// Upload job log output. `variables` are those the job was handed out with: a log
/// too long for one upload is not cut inside the value of any of them.
pub async fn upload_log(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    log: &str,
    variables: Option<&serde_json::Value>,
) {
    let job = job.into();
    upload_log_within(
        client,
        server,
        runner_id,
        job,
        token,
        &trim_log_for_upload(log, variables),
        LOG_UPLOAD_PATIENCE,
    )
    .await;
}

async fn upload_log_within(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    log: &str,
    patience: std::time::Duration,
) {
    let job_id = job.id;
    let url = format!("{server}/api/v1/runners/{runner_id}/jobs/{job_id}/log");
    let body = log.to_string();
    let sent = deliver(UPLOAD_LOG_REPORT, runner_id, job_id, patience, || {
        client
            .post(&url)
            .about(job, token)
            .header("x-job-log-mode", "replace")
            // The server adds to the log what a runner of an older protocol
            // left out of the job.
            .header(
                rg_process::ci_steps::RUNNER_PROTOCOL_HEADER,
                rg_process::ci_steps::RUNNER_PROTOCOL,
            )
            .timeout(LOG_UPLOAD_TIMEOUT)
            .body(body.clone())
    })
    .await;
    if let Err(failure) = sent {
        warn_report_lost(UPLOAD_LOG_REPORT, runner_id, Some(job_id), &failure);
    }
}

/// Add `text` to what the server has of a job's log, asked once, for a process
/// that is stopping: see [`DEREGISTER_TIMEOUT`].
pub(crate) async fn append_log_before_exit(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    text: &'static str,
) {
    let job_id = job.id;
    let request = client
        .post(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .about(job, token)
        .timeout(DEREGISTER_TIMEOUT)
        .body(text);
    send_report(request, INTERRUPTION_REPORT, runner_id, Some(job_id)).await;
}

/// Where a job's live log goes (card_e925c7cedd46): numbered pieces to
/// `/runners/{id}/jobs/{job}/log`, one at a time, each retried until it is
/// answered or the job is over. The number is what makes a retry safe: the server
/// writes a piece it has already taken only once.
///
/// A piece is not given up while the job goes on. After an outage the log goes on
/// where it was, and a server that restarted meanwhile learns from it that there
/// is one: it ends the log with a line that says why (card_c9fba9c95ece). What the
/// job prints meanwhile waits, up to [`rg_process::live_log::MAX_WAITING_BYTES`].
pub struct LiveLogUpload<'a> {
    client: &'a reqwest::Client,
    server: &'a str,
    runner_id: i64,
    job: ClaimedJob,
    token: &'a str,
    prints: rg_process::live_log::JobPrints,
    seq: u64,
}

impl<'a> LiveLogUpload<'a> {
    pub fn new(
        client: &'a reqwest::Client,
        server: &'a str,
        runner_id: i64,
        job: impl Into<ClaimedJob>,
        token: &'a str,
        prints: rg_process::live_log::JobPrints,
    ) -> Self {
        Self {
            client,
            server,
            runner_id,
            job: job.into(),
            token,
            prints,
            seq: 0,
        }
    }
}

impl rg_process::live_log::LiveSink for LiveLogUpload<'_> {
    async fn send(&mut self, text: String) -> bool {
        self.upload(text, false).await
    }

    async fn end(&mut self, why: String) {
        self.upload(why, true).await;
    }
}

impl LiveLogUpload<'_> {
    /// `cut`: the text does not follow what was sent before it.
    async fn upload(&mut self, text: String, cut: bool) -> bool {
        let url = format!(
            "{}/api/v1/runners/{}/jobs/{}/log",
            self.server, self.runner_id, self.job.id
        );
        let mut backoff = REPORT_RETRY_BACKOFF;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self
                .client
                .post(&url)
                .about(self.job, self.token)
                .header(LIVE_LOG_SEQ_HEADER, self.seq.to_string())
                .timeout(LOG_UPLOAD_TIMEOUT)
                .body(text.clone());
            if cut {
                request = request.header(LIVE_LOG_CUT_HEADER, "true");
            }
            match describe_send_failure(request).await {
                None => {
                    self.seq += 1;
                    return true;
                }
                Some(failure)
                    if failure.retryable
                        && (attempt < PROGRESS_ATTEMPTS || self.prints.goes_on()) =>
                {
                    if attempt == PROGRESS_ATTEMPTS {
                        tracing::warn!(
                            runner_id = self.runner_id,
                            job_id = self.job.id,
                            "the live log waits for the server: {}",
                            failure.detail
                        );
                    }
                    self.pause(backoff, attempt >= PROGRESS_ATTEMPTS).await;
                    backoff = (backoff * 2).min(LIVE_LOG_RETRY_MAX);
                }
                Some(failure) => {
                    warn_report_lost(LIVE_LOG_REPORT, self.runner_id, Some(self.job.id), &failure);
                    return false;
                }
            }
        }
    }

    /// Wait before a piece is sent again; no longer than the job goes on if
    /// `with_the_job`, for its end is told once this has returned.
    async fn pause(&self, pause: std::time::Duration, with_the_job: bool) {
        let until = tokio::time::Instant::now() + pause;
        while tokio::time::Instant::now() < until && (!with_the_job || self.prints.goes_on()) {
            tokio::time::sleep(REPORT_RETRY_BACKOFF.min(pause)).await;
        }
    }
}

/// The header that numbers a piece of a live log; the server's twin is
/// `rg_http::api::runners::LIVE_LOG_SEQ_HEADER`.
pub const LIVE_LOG_SEQ_HEADER: &str = "x-job-log-seq";

/// The header of a piece that does not follow the one before it; the server's
/// twin is `rg_http::api::runners::LIVE_LOG_CUT_HEADER`.
pub const LIVE_LOG_CUT_HEADER: &str = "x-job-log-cut";

/// Tell the server one step of a job of steps started, or how it ended.
///
/// Retried like the log upload: the report is idempotent (it rewrites the
/// step's row), and a lost one costs the job page the step's progress.
pub async fn report_step(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    number: usize,
    body: &serde_json::Value,
) {
    let job = job.into();
    let job_id = job.id;
    let url = format!("{server}/api/v1/runners/{runner_id}/jobs/{job_id}/steps/{number}");
    let mut backoff = REPORT_RETRY_BACKOFF;
    for attempt in 1..=PROGRESS_ATTEMPTS {
        let request = client
            .post(&url)
            .about(job, token)
            .timeout(LOG_UPLOAD_TIMEOUT)
            .json(body);
        match describe_send_failure(request).await {
            None => return,
            Some(failure) if failure.retryable && attempt < PROGRESS_ATTEMPTS => {
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            Some(failure) => {
                warn_report_lost(STEP_REPORT, runner_id, Some(job_id), &failure);
                return;
            }
        }
    }
}

/// The files of the JavaScript actions a job's steps run, fetched from the
/// server by the key each step names — only the runner holding the job may.
pub struct HttpActionArchives<'a> {
    pub client: &'a reqwest::Client,
    pub server: &'a str,
    pub runner_id: i64,
    pub job: ClaimedJob,
    pub token: &'a str,
}

impl rg_process::ci_steps::ActionArchives for HttpActionArchives<'_> {
    fn fetch<'a>(
        &'a self,
        key: &'a str,
        into: &'a std::path::Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(self.download(key, into))
    }
}

/// The caches of a job's own actions, over the runner API.
pub(crate) struct HttpCaches<'a> {
    pub(crate) notice: &'a CacheNotice,
    pub(crate) client: &'a reqwest::Client,
    pub(crate) server: &'a str,
    pub(crate) runner_id: i64,
    pub(crate) job: ClaimedJob,
    pub(crate) token: &'a str,
    pub(crate) workspace: &'a std::path::Path,
    pub(crate) packing: PackingLimits,
}

impl HttpCaches<'_> {
    /// Save in post-step order. A conflict means that ownership ended, so
    /// even packing the remaining paths would race workspace cleanup.
    pub(crate) async fn save_pending<'a>(
        &self,
        caches: &'a [(String, Vec<String>)],
    ) -> Vec<(&'a str, anyhow::Error)> {
        let mut errors = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (key, paths) in caches.iter().rev() {
            let version = rg_process::kept_files::cache_paths_version(paths);
            if !seen.insert((key, version.clone())) {
                continue;
            }
            if let Err(error) = save_cache_versioned(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
                key,
                paths,
                &version,
                self.workspace,
                self.packing,
                self.notice,
            )
            .await
            {
                let canceled = error.is::<Canceled>();
                errors.push((key.as_str(), error));
                if canceled {
                    break;
                }
            }
        }
        errors
    }
}

impl rg_process::ci_steps::BuiltInCaches for HttpCaches<'_> {
    fn restore<'a>(
        &'a self,
        key: &'a str,
        paths: &'a [String],
    ) -> rg_process::ci_steps::CacheAnswer<'a, bool> {
        Box::pin(async move {
            let (key, _) =
                crate::executor::cache_of(key, paths, &[]).map_err(|error| format!("{error:#}"))?;
            self.restore_versioned(&key, &[], paths, false)
                .await
                .map(|hit| hit.is_some())
        })
    }

    fn restore_versioned<'a>(
        &'a self,
        key: &'a str,
        restore_keys: &'a [String],
        paths: &'a [String],
        lookup_only: bool,
    ) -> rg_process::ci_steps::CacheAnswer<'a, Option<rg_process::ci_steps::CacheRestoreOutcome>>
    {
        Box::pin(async move {
            let version = rg_process::kept_files::cache_paths_version(paths);
            restore_cache_versioned(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
                key,
                restore_keys,
                &version,
                lookup_only,
                self.workspace,
                self.packing.most,
                self.notice,
            )
            .await
            .map_err(|error| format!("{error:#}"))
        })
    }

    fn save_versioned<'a>(
        &'a self,
        key: &'a str,
        paths: &'a [String],
    ) -> rg_process::ci_steps::CacheAnswer<'a, bool> {
        Box::pin(async move {
            let version = rg_process::kept_files::cache_paths_version(paths);
            match save_cache_versioned(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
                key,
                paths,
                &version,
                self.workspace,
                self.packing,
                self.notice,
            )
            .await
            {
                Ok(()) => Ok(true),
                Err(error)
                    if error.is::<CachePresent>()
                        || format!("{error:#}").contains("there is nothing at its paths:") =>
                {
                    Ok(false)
                }
                Err(error) => Err(format!("{error:#}")),
            }
        })
    }
}

/// The artifacts of a job's `actions/upload-artifact` and
/// `actions/download-artifact` steps, over the runner API.
pub(crate) struct HttpArtifacts<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) server: &'a str,
    pub(crate) runner_id: i64,
    pub(crate) job: ClaimedJob,
    pub(crate) token: &'a str,
    pub(crate) workspace: &'a std::path::Path,
    pub(crate) archive_max_bytes: Option<u64>,
}

impl rg_process::ci_steps::BuiltInArtifacts for HttpArtifacts<'_> {
    fn publish<'a>(
        &'a self,
        request: rg_process::ci_steps::UploadRequest<'a>,
    ) -> rg_process::ci_steps::ArtifactAnswer<'a, rg_process::ci_steps::Uploaded> {
        Box::pin(async move {
            let archive = crate::workspace::job_artifact_path(self.workspace);
            let ws = self.workspace.to_path_buf();
            let paths = request.paths.to_vec();
            let archive_pack = archive.clone();
            let most = self.archive_max_bytes;
            let include_hidden = request.include_hidden_files;
            let packing = rg_process::packing::StopOnDrop::default();
            let stop = packing.stop();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::executor::pack_artifact_with_options(
                    &ws,
                    &paths,
                    &archive_pack,
                    most,
                    &stop,
                    include_hidden,
                )
            })
            .await
            .map_err(|error| format!("artifact packing task failed: {error}"))?
            .map_err(|error| format!("{error:#}"))?;
            if let crate::executor::PackOutcome::NoFiles(why) = outcome {
                remove_spool_if_present(&archive).await;
                return Ok(rg_process::ci_steps::Uploaded::NoFiles(why));
            }
            let staged = stage_artifact(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
                &archive,
            )
            .await;
            remove_spool_if_present(&archive).await;
            let staged = staged.map_err(|error| format!("{error:#}"))?;
            let published = publish_artifact_with_options(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
                request.name,
                &staged,
                request.retention_days,
                request.overwrite,
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
            Ok(rg_process::ci_steps::Uploaded::Published {
                id: published.id,
                warning: published.warning,
            })
        })
    }

    fn download<'a>(
        &'a self,
        wanted: &'a rg_process::artifact_files::Wanted,
    ) -> rg_process::ci_steps::ArtifactAnswer<'a, Vec<String>> {
        Box::pin(async move {
            let listed = list_job_artifacts(
                self.client,
                self.server,
                self.runner_id,
                self.job,
                self.token,
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
            let selected = wanted.select(&listed)?;
            let mut budget =
                rg_process::artifact_files::UnpackBudget::for_step(self.archive_max_bytes);
            let download_cap = self
                .archive_max_bytes
                .unwrap_or(rg_process::artifact_files::DEFAULT_MAX_UNPACKED_BYTES);
            let spool = crate::workspace::artifact_download_spool_path(self.workspace);
            let mut downloaded_names = Vec::with_capacity(selected.len());
            for (artifact, into) in selected {
                download_job_artifact(
                    self.client,
                    self.server,
                    self.runner_id,
                    self.job,
                    self.token,
                    artifact.id,
                    &spool,
                    download_cap,
                    artifact.sha256.as_deref(),
                )
                .await
                .map_err(|error| format!("artifact '{}': {error:#}", artifact.name))?;
                let spool_read = spool.clone();
                let ws = self.workspace.to_path_buf();
                let packing = rg_process::packing::StopOnDrop::default();
                let stop = packing.stop();
                let unpacked = tokio::task::spawn_blocking(move || {
                    rg_process::artifact_files::lay_within(
                        &spool_read,
                        &ws,
                        &into,
                        &mut budget,
                        &stop,
                    )?;
                    Ok::<_, std::io::Error>(budget)
                })
                .await;
                remove_spool_if_present(&spool).await;
                budget = unpacked
                    .map_err(|error| format!("artifact unpack task failed: {error}"))?
                    .map_err(|error| format!("artifact '{}': {error}", artifact.name))?;
                downloaded_names.push(artifact.name);
            }
            Ok(downloaded_names)
        })
    }
}

impl HttpActionArchives<'_> {
    /// Spool the archive named `key` to `into`.
    pub async fn download(&self, key: &str, into: &std::path::Path) -> Result<(), String> {
        {
            let response = self
                .client
                .get(format!(
                    "{}/api/v1/runners/{}/jobs/{}/actions/{key}",
                    self.server, self.runner_id, self.job.id
                ))
                .about(self.job, self.token)
                .send()
                .await
                .map_err(|error| format!("the server did not answer: {error}"))?;
            if !response.status().is_success() {
                let status = response.status();
                return Err(format!(
                    "the server answered {status}: {}",
                    response.text().await.unwrap_or_default()
                ));
            }
            spool_response_body(response, into, "action archive")
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:#}"))
        }
    }
}

pub async fn download_workspace(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
) -> Result<PathBuf> {
    let job = job.into();
    let job_id = job.id;
    let response = client
        .get(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/workspace"
        ))
        .about(job, token)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        anyhow::bail!(
            "workspace download failed ({status}): {}",
            response.text().await.unwrap_or_default()
        );
    }
    let workspace = job_workspace_path(job_id);
    if let Some(parent) = workspace.parent() {
        tokio::fs::create_dir_all(parent).await.with_context(|| {
            format!(
                "failed to create runner workspace parent `{}` (set TMPDIR to a writable directory)",
                parent.display()
            )
        })?;
    }
    let spool = workspace_download_spool_path(&workspace);
    let spool_outcome = spool_response_body(response, &spool, "workspace").await;
    let unpack_outcome = match spool_outcome {
        Ok(_) => {
            let unpack_path = workspace.clone();
            let spool_path = spool.clone();
            match tokio::task::spawn_blocking(move || {
                unpack_archive_from_file(&spool_path, &unpack_path, "runner workspace")
            })
            .await
            {
                Ok(inner) => inner,
                Err(error) => Err(anyhow::anyhow!(
                    "unpacking the workspace archive panicked: {error}"
                )),
            }
        }
        Err(error) => Err(error),
    };
    // The spool is this download's alone and nothing else reads it, so it goes
    // whether the unpack succeeded or not — mirrors `save_cache`'s cleanup of
    // its packed archive on the upload side.
    remove_download_spool(&spool, job_id, "workspace").await;
    unpack_outcome?;
    Ok(workspace)
}

/// Replace `unpack_path` with the contents of a tar archive already on disk.
///
/// Every message names the path: the workspace lives under `TMPDIR`, so in a
/// container the failure is usually "that directory is read-only / owned by
/// another uid", and a bare `Permission denied (os error 13)` doesn't tell the
/// operator which directory to fix — or that `TMPDIR` is the knob. `what` names
/// what is being written so the same helper serves both the workspace tar and
/// the CI cache tar without either error line lying about which one broke.
fn unpack_archive_from_file(
    archive: &std::path::Path,
    unpack_path: &std::path::Path,
    what: &str,
) -> Result<()> {
    rg_process::job_directory::remove(unpack_path)
        .with_context(|| format!("failed to remove stale {what} `{}`", unpack_path.display()))?;
    std::fs::create_dir_all(unpack_path).with_context(|| {
        format!(
            "failed to create {what} `{}` (set TMPDIR to a writable directory)",
            unpack_path.display()
        )
    })?;
    let file = std::fs::File::open(archive).with_context(|| {
        format!(
            "failed to open {what} download spool `{}`",
            archive.display()
        )
    })?;
    rg_process::workspace_archive::unpack_into(std::io::BufReader::new(file), unpack_path)
        .with_context(|| format!("failed to unpack {what} into `{}`", unpack_path.display()))?;
    Ok(())
}

fn with_cache_key(request: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
    // HTTP trims surrounding whitespace. Literal percent escapes are part of the key.
    if key.trim() == key && key.bytes().all(|b| matches!(b, b' '..=b'~')) {
        request.header("x-cache-key", key)
    } else {
        request
            .header("x-cache-key", urlencoding::encode(key).as_ref())
            .header("x-plombir-git-cache-key-encoded", "1")
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn restore_cache(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    key: &str,
    workspace: &std::path::Path,
    notice: &CacheNotice,
) -> Result<bool> {
    let job = job.into();
    let job_id = job.id;
    let request = client
        .get(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/cache"
        ))
        .about(job, token);
    let response = with_cache_key(request, key).send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !response.status().is_success() {
        anyhow::bail!(
            "cache restore failed: {}",
            response.text().await.unwrap_or_default()
        );
    }
    if let Some(parent) = workspace.parent() {
        tokio::fs::create_dir_all(parent).await.with_context(|| {
            format!(
                "failed to prepare CI cache spool directory `{}`",
                parent.display()
            )
        })?;
    }
    let spool = cache_download_spool_path(workspace);
    let spool_outcome = spool_response_body(response, &spool, "cache").await;
    let unpack_outcome = match spool_outcome {
        Ok(_) => unpack_downloaded_cache(&spool, workspace, None, notice).await,
        Err(error) => Err(error),
    };
    remove_download_spool(&spool, job_id, "cache").await;
    unpack_outcome?;
    Ok(true)
}

/// Protocol-12 versioned cache lookup/restore with ordered `restore-keys`
/// fallbacks and optional `lookup_only`.
#[allow(clippy::too_many_arguments)]
pub async fn restore_cache_versioned(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    key: &str,
    restore_keys: &[String],
    version: &str,
    lookup_only: bool,
    workspace: &std::path::Path,
    most: Option<u64>,
    notice: &CacheNotice,
) -> Result<Option<rg_process::ci_steps::CacheRestoreOutcome>> {
    let job = job.into();
    let job_id = job.id;
    let body = serde_json::json!({
        "key": key,
        "restore_keys": restore_keys,
        "version": version,
        "lookup_only": lookup_only,
    });
    let response = client
        .post(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/cache/restore"
        ))
        .about(job, token)
        .json(&body)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        anyhow::bail!(
            "versioned cache restore failed ({}): {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
    }
    let exact = response
        .headers()
        .get("x-plombir-git-cache-hit")
        .and_then(|value| value.to_str().ok())
        == Some("exact");
    let matched_key = response
        .headers()
        .get("x-plombir-git-cache-matched-key")
        .and_then(|value| value.to_str().ok())
        .and_then(|encoded| urlencoding::decode(encoded).ok())
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_else(|| key.to_owned());

    if !lookup_only {
        if let Some(parent) = workspace.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!(
                    "failed to prepare CI cache spool directory `{}`",
                    parent.display()
                )
            })?;
        }
        let spool = cache_download_spool_path(workspace);
        let spool_outcome = spool_response_body(response, &spool, "cache").await;
        let unpack_outcome = match spool_outcome {
            Ok(_) => unpack_downloaded_cache(&spool, workspace, most, notice).await,
            Err(error) => Err(error),
        };
        remove_download_spool(&spool, job_id, "cache").await;
        unpack_outcome?;
    }

    Ok(Some(rg_process::ci_steps::CacheRestoreOutcome {
        exact,
        matched_key,
    }))
}

/// Copy one response body onto disk a chunk at a time and return the size
/// written, verifying the declared `Content-Length` where the server sent one.
///
/// The two runner download endpoints answer with the same class of payload the
/// server side used to build in memory before `card_c1aa8089607d` — a workspace
/// tar as large as the repository, a CI cache archive up to a gigabyte
/// (`[ci].archive_max_mb` of the server says how large). Reading them through
/// `response.bytes()` on the client rebuilt that heap allocation one hop away,
/// so a runner in a container with a memory limit would OOM on a legitimate
/// large cache — the transfer would land, and the process would die restoring
/// it. Streaming onto disk keeps what the process holds at one chunk instead of
/// one archive.
///
/// The tail check on `Content-Length` (present on the CI cache route, absent on
/// the workspace route because `git archive` is chunked) is what tells a
/// mid-transfer disconnect from a valid short tar: a truncated tar looks like a
/// short-but-valid one to `unpack`, silently omitting the entries that never
/// arrived.
async fn unpack_downloaded_cache(
    spool: &std::path::Path,
    workspace: &std::path::Path,
    most: Option<u64>,
    notice: &CacheNotice,
) -> Result<()> {
    let stopping = StopOnDrop::default();
    let stop = stopping.stop();
    let workspace = workspace.to_path_buf();
    let spool_path = spool.to_path_buf();
    let notice = notice.clone();
    rg_process::work_lock::run_blocking(move || {
        let file = std::fs::File::open(&spool_path).with_context(|| {
            format!(
                "failed to open cache download spool {}",
                spool_path.display()
            )
        })?;
        let mut budget = rg_process::artifact_files::UnpackBudget::for_step(most);
        rg_process::workspace_archive::unpack_cache(
            &notice,
            std::io::BufReader::new(file),
            &workspace,
            &mut budget,
            &stop,
        )
        .context("unpack job cache")
    })
    .await
    .context("unpacking the cache archive panicked")?
}

async fn spool_response_body(
    response: reqwest::Response,
    spool: &std::path::Path,
    what: &str,
) -> Result<u64> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let declared = response.content_length();
    let mut file = tokio::fs::File::create(spool).await.with_context(|| {
        format!(
            "failed to create {what} download spool `{}`",
            spool.display()
        )
    })?;
    let mut stream = response.bytes_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("{what} download stream failed"))?;
        file.write_all(&chunk).await.with_context(|| {
            format!(
                "failed to write {what} download spool `{}`",
                spool.display()
            )
        })?;
        written += chunk.len() as u64;
    }
    file.flush().await.with_context(|| {
        format!(
            "failed to flush {what} download spool `{}`",
            spool.display()
        )
    })?;
    if let Some(declared) = declared {
        if declared != written {
            anyhow::bail!(
                "{what} download truncated: server declared {declared} bytes but body carried \
                 {written}"
            );
        }
    }
    Ok(written)
}

/// Remove a download spool on every exit path, logging (never propagating) an
/// unexpected failure — the outcome of the download itself already reached the
/// caller by the time this runs.
async fn remove_download_spool(spool: &std::path::Path, job_id: i64, what: &str) {
    if let Err(error) = tokio::fs::remove_file(spool).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                job_id,
                path = %spool.display(),
                %error,
                "failed to remove the {what} download spool"
            );
        }
    }
}

/// What a server that does not say its limit takes of one archive of a cache or
/// of an artifact.
const UNSAID_ARCHIVE_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// Send an already-packed archive as a request body without reading it into
/// memory.
///
/// Both upload routes take an archive as large as the build that produced it,
/// and both used to be handed a `Vec<u8>` of exactly that size: the runner paid
/// the archive twice, once on disk and once on the heap, for the whole duration
/// of the transfer. `ReaderStream` hands the file to hyper a chunk at a time,
/// so what this process holds is a chunk rather than a build.
async fn archive_body(path: &std::path::Path) -> Result<reqwest::Body> {
    let file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("failed to open the packed archive `{}`", path.display()))?;
    Ok(reqwest::Body::wrap_stream(
        tokio_util::io::ReaderStream::new(file),
    ))
}

/// Pack `paths` out of the workspace into `archive`, returning its size.
///
/// Packed to a file rather than to a `Vec`, and packed *beside* the workspace
/// rather than inside it — an archive written into the very tree it is walking
/// races that walk. The writing stops at `most` bytes
/// ([`rg_process::archive_limit`]).
fn pack_cache_archive(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &rg_process::packing::Stop,
    notice: &CacheNotice,
) -> Result<u64> {
    let file = std::fs::File::create(archive)
        .with_context(|| format!("failed to create the cache archive `{}`", archive.display()))?;
    let file = rg_process::archive_limit::Limited::new(file, most);
    let mut builder = rg_process::workspace_archive::WorkspaceArchive::new(workspace, file)?
        .for_cache(notice)
        .stopped_by(stop);
    let kept = builder
        .append_declared(paths)
        .context("failed to add to the cache archive")?;
    if let Some(why) = kept.is_no_cache(paths) {
        anyhow::bail!(why);
    }
    let mut file = builder.finish()?;
    use std::io::Write;
    file.flush()?;
    let len = std::fs::metadata(archive)
        .with_context(|| {
            format!(
                "failed to measure the cache archive `{}`",
                archive.display()
            )
        })?
        .len();
    Ok(len)
}

/// A job that the server does not count as this runner's any more.
#[derive(Debug)]
pub(crate) struct Canceled;

#[derive(Debug)]
pub(crate) struct CachePresent;
impl std::fmt::Display for CachePresent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cache already present; kept the first archive")
    }
}
impl std::error::Error for CachePresent {}

impl std::fmt::Display for Canceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the job was canceled on the server")
    }
}

impl std::error::Error for Canceled {}

/// What a cache or an artifact of a job may take to be packed.
#[derive(Debug, Clone, Copy)]
pub struct PackingLimits {
    /// Of the bytes of its archive.
    pub most: Option<u64>,
    /// The end of the time of its job.
    pub deadline: Deadline,
    /// How often the server is asked meanwhile whether the job is this runner's.
    pub liveness_interval: std::time::Duration,
}

impl Default for PackingLimits {
    /// None but that the job is still this runner's.
    fn default() -> Self {
        Self {
            most: None,
            deadline: Deadline::of_a_job(0),
            liveness_interval: crate::commands::JOB_LIVENESS_INTERVAL,
        }
    }
}

impl PackingLimits {
    /// What `work` makes of `archive`, on a thread of its own. The time of the job and
    /// its cancellation stop it, and it leaves no archive behind that is not whole.
    pub(crate) async fn pack<T: Send + 'static>(
        self,
        (client, server, runner_id, job, token): (&reqwest::Client, &str, i64, ClaimedJob, &str),
        archive: &std::path::Path,
        work: impl FnOnce(&std::path::Path, Option<u64>, &Stop) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let packing = StopOnDrop::default();
        let stop = packing.stop();
        let archive = archive.to_path_buf();
        let packed = tokio::task::spawn_blocking(move || {
            let packed = work(&archive, self.most, &stop);
            if packed.is_err() {
                // Nobody may be waiting for this any more. It is not there when it could
                // not be made.
                std::fs::remove_file(&archive).ok();
            }
            packed
        });
        let in_time = self.deadline.within(packed);
        let owned = crate::commands::while_job_is_owned(in_time, self.liveness_interval, || {
            job_liveness(client, server, runner_id, job, token)
        });
        match owned.await {
            None => Err(Canceled.into()),
            Some(Err(late)) => Err(late.into()),
            Some(Ok(packed)) => packed.context("the packing panicked")?,
        }
    }
}

/// Pack `paths` and upload them as a protocol-12 versioned cache under `(key,
/// version)`.
#[allow(clippy::too_many_arguments)]
pub async fn save_cache_versioned(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    key: &str,
    paths: &[String],
    version: &str,
    workspace: &std::path::Path,
    limits: PackingLimits,
    notice: &CacheNotice,
) -> Result<()> {
    save_cache_inner(
        client,
        server,
        runner_id,
        job.into(),
        token,
        key,
        paths,
        Some(version),
        workspace,
        limits,
        notice,
    )
    .await
}

/// Pack `paths` and hand them to the server as the cache `key`, unless they are
/// more than `limits` allow: then nothing is sent and the error is a
/// [`rg_process::archive_limit::TooLarge`] or a [`rg_process::packing::OutOfTime`].
#[allow(clippy::too_many_arguments)]
pub async fn save_cache(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    key: &str,
    paths: &[String],
    workspace: &std::path::Path,
    limits: PackingLimits,
    notice: &CacheNotice,
) -> Result<()> {
    save_cache_inner(
        client,
        server,
        runner_id,
        job.into(),
        token,
        key,
        paths,
        None,
        workspace,
        limits,
        notice,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_cache_inner(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    key: &str,
    paths: &[String],
    version: Option<&str>,
    workspace: &std::path::Path,
    limits: PackingLimits,
    notice: &CacheNotice,
) -> Result<()> {
    let job_id = job.id;
    let archive = cache_archive_path(workspace);
    let paths = paths.to_vec();
    let pack_workspace = workspace.to_path_buf();
    let about = (client, server, runner_id, job, token);
    let notice = notice.clone();
    let packed = limits.pack(about, &archive, move |archive, most, stop| {
        pack_cache_archive(&pack_workspace, &paths, archive, most, stop, &notice)
    });
    let outcome = match packed.await {
        Ok(len) => {
            upload_cache_archive(
                client, server, runner_id, job, token, key, version, &archive, len,
            )
            .await
        }
        Err(error) => Err(error),
    };
    // The packed archive is this save's alone and nothing else ever reads it,
    // so it goes whether the upload succeeded or not.
    if let Err(error) = tokio::fs::remove_file(&archive).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                job_id,
                path = %archive.display(),
                %error,
                "failed to remove the packed cache archive"
            );
        }
    }
    outcome
}

/// Hand one packed cache archive to the server, or say why it was not sent.
#[allow(clippy::too_many_arguments)]
async fn upload_cache_archive(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    key: &str,
    version: Option<&str>,
    archive: &std::path::Path,
    len: u64,
) -> Result<()> {
    let job_id = job.id;
    if len == 0 {
        return Ok(());
    }
    let mut request = client
        .put(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/cache"
        ))
        .about(job, token)
        .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
        .header(reqwest::header::CONTENT_LENGTH, len);
    request = with_cache_key(request, key);
    if let Some(version) = version {
        request = request.header("x-plombir-git-cache-version", version);
    }
    let response = request.body(archive_body(archive).await?).send().await?;
    if response.status() == reqwest::StatusCode::CONFLICT {
        return Err(Canceled.into());
    }
    if response
        .headers()
        .contains_key("x-plombir-git-cache-present")
    {
        return Err(CachePresent.into());
    }
    if !response.status().is_success() {
        let status = response.status();
        anyhow::bail!(
            "cache upload failed ({status}): {}",
            response.text().await.unwrap_or_default()
        );
    }
    Ok(())
}

/// An artifact was answered with `413`: the words of whoever answered. That may be
/// the server, for one of its limits, or a proxy before it, for its own.
#[derive(Debug)]
pub(crate) struct AnsweredTooLarge(String);

impl std::fmt::Display for AnsweredTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AnsweredTooLarge {}

/// Why `step` of publishing an artifact was not done; [`AnsweredTooLarge`] for a
/// `413`.
async fn artifact_refusal(step: &str, response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let answer = response.text().await.unwrap_or_default();
    let said = format!("{step} failed ({status}): {}", body_excerpt(&answer));
    if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        anyhow::Error::new(AnsweredTooLarge(said))
    } else {
        anyhow::Error::msg(said)
    }
}

/// Stream a packed artifact archive into the job's server-side storage and
/// answer with the path it landed on.
///
/// The publish call below takes JSON metadata only — an artifact-sized request
/// body is exactly what it exists to avoid — so the bytes travel here and only
/// the resulting path travels there. Kept a separate call rather than folded
/// into [`publish_artifact_with_options`] so each URL is one function, which is what
/// `runner_route_coverage_tests` can hold against the route table.
pub async fn stage_artifact(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    archive: &std::path::Path,
) -> Result<String> {
    let job = job.into();
    let job_id = job.id;
    let len = tokio::fs::metadata(archive)
        .await
        .with_context(|| {
            format!(
                "failed to measure the packed artifact archive `{}`",
                archive.display()
            )
        })?
        .len();
    if len == 0 {
        anyhow::bail!("packed artifact archive is empty");
    }
    let response = client
        .put(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/artifacts/staging"
        ))
        .about(job, token)
        .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
        .header(reqwest::header::CONTENT_LENGTH, len)
        .body(archive_body(archive).await?)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(artifact_refusal("artifact staging", response).await);
    }
    #[derive(serde::Deserialize)]
    struct Staged {
        file_path: String,
    }
    let staged: Staged = response
        .json()
        .await
        .context("artifact staging answered a body this runner cannot read")?;
    Ok(staged.file_path)
}

/// Outcome of publishing one staged artifact on the server.
#[derive(Debug)]
pub struct PublishedArtifact {
    pub id: i64,
    pub warning: Option<String>,
}

/// Publish the metadata row that names an already-staged archive, which is what
/// makes the artifact appear on the pipeline.
#[allow(clippy::too_many_arguments)]
pub async fn publish_artifact_with_options(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    name: &str,
    staged_path: &str,
    retention_days: Option<u32>,
    overwrite: bool,
) -> Result<PublishedArtifact> {
    let job = job.into();
    let job_id = job.id;
    let mut payload = serde_json::json!({
        "name": name,
        "file_path": staged_path,
        "overwrite": overwrite,
    });
    if let Some(days) = retention_days {
        payload["retention_days"] = serde_json::json!(days);
    }
    let response = client
        .post(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/artifacts"
        ))
        .about(job, token)
        .json(&payload)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(artifact_refusal("artifact publication", response).await);
    }
    #[derive(serde::Deserialize)]
    struct Created {
        id: i64,
        #[serde(default)]
        warning: Option<String>,
    }
    let created: Created = response
        .json()
        .await
        .context("artifact publication answered a body this runner cannot read")?;
    Ok(PublishedArtifact {
        id: created.id,
        warning: created.warning,
    })
}

/// List non-expired artifacts belonging to the same pipeline as `job`.
pub async fn list_job_artifacts(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
) -> Result<Vec<rg_process::artifact_files::ListedArtifact>> {
    let job = job.into();
    let job_id = job.id;
    let response = client
        .get(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/artifacts"
        ))
        .about(job, token)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!(
            "listing pipeline artifacts failed ({status}): {}",
            body_excerpt(&body)
        );
    }
    response
        .json()
        .await
        .context("listing pipeline artifacts answered a body this runner cannot read")
}

/// Stream an artifact of `job`'s pipeline into `into`, enforcing `max_bytes`
/// and verifying `expected_sha256` if provided.
#[allow(clippy::too_many_arguments)]
pub async fn download_job_artifact(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    artifact_id: i64,
    into: &std::path::Path,
    max_bytes: u64,
    expected_sha256: Option<&str>,
) -> Result<()> {
    use sha2::Digest as _;
    use tokio::io::AsyncWriteExt as _;

    let job = job.into();
    let job_id = job.id;
    let mut response = client
        .get(format!(
            "{server}/api/v1/runners/{runner_id}/jobs/{job_id}/artifacts/{artifact_id}"
        ))
        .about(job, token)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!(
            "downloading artifact #{artifact_id} failed ({status}): {}",
            body_excerpt(&body)
        );
    }
    if let Some(len) = response.content_length() {
        if len > max_bytes {
            anyhow::bail!(
                "artifact #{artifact_id} ({len} bytes) exceeds the {max_bytes}-byte limit"
            );
        }
    }
    let write_result: Result<()> = async {
        let mut file = tokio::fs::File::create(into).await.with_context(|| {
            format!(
                "failed to create artifact download file `{}`",
                into.display()
            )
        })?;
        let mut hasher = sha2::Sha256::new();
        let mut written = 0_u64;
        while let Some(chunk) = response.chunk().await? {
            written = written
                .checked_add(chunk.len() as u64)
                .filter(|total| *total <= max_bytes)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "artifact #{artifact_id} exceeds the {max_bytes}-byte download limit"
                    )
                })?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if let Some(expected) = expected_sha256 {
            let actual = format!("{:x}", hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected) {
                anyhow::bail!(
                    "artifact #{artifact_id} digest mismatch (expected {expected}, got {actual})"
                );
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = write_result {
        remove_spool_if_present(into).await;
        return Err(error);
    }
    Ok(())
}

async fn remove_spool_if_present(path: &std::path::Path) {
    if let Err(error) = tokio::fs::remove_file(path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to remove temporary artifact spool"
            );
        }
    }
}

/// How a job ended, kept until the server has taken it.
#[derive(Clone, Debug)]
pub(crate) struct JobEnd {
    pub(crate) status: &'static str,
    pub(crate) exit_code: i32,
    /// What a job of steps left for the jobs that need it, which read it as
    /// `needs.<id>.outputs.*`. Sent with the finish, so a job is never seen
    /// settled without them.
    pub(crate) outputs: std::collections::BTreeMap<String, String>,
}

impl JobEnd {
    /// The end of a job that has run. One that failed leaves its outputs too: a
    /// job that runs after a failure may read them.
    pub(crate) fn of(exit_code: i32, outputs: std::collections::BTreeMap<String, String>) -> Self {
        Self {
            status: if exit_code == 0 { "success" } else { "failed" },
            exit_code,
            outputs,
        }
    }

    /// A job that failed before its script ran, or without being asked to.
    pub(crate) fn failed() -> Self {
        Self {
            status: "failed",
            exit_code: -1,
            outputs: Default::default(),
        }
    }
}

/// Report job completion, until the server takes it.
///
/// Nobody but this process knows how the job ended. While the report does not
/// arrive the job is `running` on the server, and once this process stops naming
/// it the server ends it as lost. So a transient failure (transport error, a
/// server restarting, 5xx) is waited out for [`FINISH_JOB_PATIENCE`]; a 4xx is
/// reported once and dropped, because repeating it changes nothing.
pub async fn finish_job(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: impl Into<ClaimedJob>,
    token: &str,
    status: &'static str,
    exit_code: i32,
) {
    let end = JobEnd {
        status,
        exit_code,
        outputs: Default::default(),
    };
    report_end(client, server, runner_id, job.into(), token, &end).await;
}

/// [`finish_job`] for a [`JobEnd`]. Whether the job is over for the server too.
pub(crate) async fn report_end(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    end: &JobEnd,
) -> bool {
    let request = finish_request(
        client,
        server,
        runner_id,
        job,
        token,
        end,
        FINISH_JOB_TIMEOUT,
    );
    report_end_within(runner_id, job, FINISH_JOB_PATIENCE, request).await
}

/// [`report_end`] once, for a process that is stopping: see [`DEREGISTER_TIMEOUT`].
pub(crate) async fn report_end_before_exit(
    client: &reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &str,
    end: &JobEnd,
) -> bool {
    let request = finish_request(
        client,
        server,
        runner_id,
        job,
        token,
        end,
        DEREGISTER_TIMEOUT,
    );
    report_end_within(runner_id, job, std::time::Duration::ZERO, request).await
}

fn finish_request<'a>(
    client: &'a reqwest::Client,
    server: &str,
    runner_id: i64,
    job: ClaimedJob,
    token: &'a str,
    end: &JobEnd,
    timeout: std::time::Duration,
) -> impl Fn() -> reqwest::RequestBuilder + 'a {
    let job_id = job.id;
    let url = format!("{server}/api/v1/runners/{runner_id}/jobs/{job_id}/finish");
    let mut payload = serde_json::json!({"status": end.status, "exit_code": end.exit_code});
    if !end.outputs.is_empty() {
        payload["outputs"] = serde_json::json!(end.outputs);
    }
    move || {
        client
            .post(&url)
            .about(job, token)
            // As with the log: an older one is told apart by sending none.
            .header(
                rg_process::ci_steps::RUNNER_PROTOCOL_HEADER,
                rg_process::ci_steps::RUNNER_PROTOCOL,
            )
            .timeout(timeout)
            .json(&payload)
    }
}

async fn report_end_within(
    runner_id: i64,
    job: ClaimedJob,
    patience: std::time::Duration,
    request: impl Fn() -> reqwest::RequestBuilder,
) -> bool {
    let job_id = job.id;
    match deliver(FINISH_JOB_REPORT, runner_id, job_id, patience, request).await {
        Ok(()) => true,
        // The server had already settled the job — canceled while it ran, most
        // often. The report still landed where it matters: the same transaction
        // put this runner back to `online`.
        Err(failure) if failure.status == Some(reqwest::StatusCode::CONFLICT) => {
            tracing::info!(
                runner_id,
                job_id,
                "the server had already settled this job; its result was not applied"
            );
            true
        }
        Err(failure) => {
            warn_report_lost(FINISH_JOB_REPORT, runner_id, Some(job_id), &failure);
            // Not this runner's any more: nothing of it is left to give back.
            failure.status == Some(reqwest::StatusCode::NOT_FOUND)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{
        body_excerpt, error_chain, finish_job, finish_request, job_liveness, pack_cache_archive,
        publish_artifact_with_options, report_end_within, send_heartbeat, stage_artifact,
        start_job, trim_log_for_upload, unpack_archive_from_file, upload_log, upload_log_within,
        AnsweredTooLarge, ClaimedJob, JobEnd, JobLiveness, JobStart, FINISH_JOB_TIMEOUT,
        LOG_UPLOAD_MAX_BYTES, MAX_LOGGED_BODY,
    };

    /// The cache half of `executor`'s
    /// `packing_an_artifact_never_follows_a_symlink_out_of_the_workspace`: a
    /// cache is uploaded to the server and restored into every later job, so a
    /// followed link would carry the runner host's files to all of them
    /// (card_79b1c2a906ec).
    #[cfg(unix)]
    #[test]
    fn packing_a_cache_never_follows_a_symlink_out_of_the_workspace() {
        use std::os::unix::fs::symlink;
        const SECRET: &[u8] = b"runner-host-cache-secret";

        let root = tempfile::tempdir().unwrap();
        // Archives land outside the tree under test: one written inside a
        // directory a followed link walks would grow by reading itself.
        let output = tempfile::tempdir().unwrap();
        let workspace = root.path().join("job-7");
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(root.path().join("runner.toml"), SECRET).unwrap();
        symlink("../../runner.toml", workspace.join("target/relative")).unwrap();
        symlink(
            root.path().join("runner.toml"),
            workspace.join("target/absolute"),
        )
        .unwrap();
        symlink("..", workspace.join("leak-relative")).unwrap();
        symlink(root.path(), workspace.join("leak-absolute")).unwrap();
        let carries_secret = |archive: &std::path::Path| {
            let bytes = std::fs::read(archive).unwrap();
            bytes.windows(SECRET.len()).any(|window| window == SECRET)
        };

        let archive = output.path().join("target.tar");
        pack_cache_archive(
            &workspace,
            &["target".to_string()],
            &archive,
            None,
            &Default::default(),
            &Default::default(),
        )
        .expect("target must pack");
        assert!(
            !carries_secret(&archive),
            "the cache carries a file a symlink inside `target` points at"
        );

        for declared in ["leak-relative", "leak-absolute/runner.toml"] {
            let archive = output
                .path()
                .join(format!("{}.tar", declared.replace('/', "-")));
            let error = pack_cache_archive(
                &workspace,
                &[declared.to_string()],
                &archive,
                None,
                &Default::default(),
                &Default::default(),
            )
            .expect_err("a declared path resolving out of the workspace must be refused");
            assert!(
                format!("{error:#}").contains("leaves the CI workspace"),
                "{declared}: {error:#}"
            );
            assert!(
                !archive.exists() || !carries_secret(&archive),
                "the cache for `{declared}` carries the target's bytes"
            );
        }
    }

    /// Sink that keeps every formatted log line so a test can assert on what the
    /// operator would actually have seen.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    /// Install a scoped subscriber capturing warnings on this thread. The guard
    /// must stay alive for the whole test (`#[tokio::test]` is single-threaded,
    /// so the awaited code runs on the same thread).
    fn capture_logs() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, guard)
    }

    struct FakeServer {
        url: String,
        requests: Arc<AtomicUsize>,
    }

    impl FakeServer {
        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    /// Read one HTTP request (headers plus the body it declares) off the socket,
    /// so the client always sees a reply instead of a reset connection.
    async fn read_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<()> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..read]);
            let Some(header_end) = buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|at| at + 4)
            else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let body_len = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= header_end + body_len {
                return Ok(());
            }
        }
    }

    /// Minimal HTTP server answering every request with one canned status/body
    /// and counting how many it served. The workspace carries no HTTP-mock
    /// dependency, and these calls only need a socket that talks back.
    async fn spawn_fake_server(status_line: &'static str, body: &'static str) -> FakeServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let served = Arc::clone(&served);
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                tokio::spawn(async move {
                    if read_request(&mut stream).await.is_ok() {
                        served.fetch_add(1, Ordering::SeqCst);
                        if stream.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                        if stream.shutdown().await.is_err() {
                            // Client closed after reading the response.
                        }
                    }
                });
            }
        });
        FakeServer { url, requests }
    }

    /// Whoever answers an artifact with `413`, and at which step, the job fails for
    /// it and its log has the answer. Another answer is not one about the size.
    #[tokio::test]
    async fn cache_post_job_conflict_stops_later_saves() {
        let server = spawn_fake_server("409 Conflict", "job is no longer active").await;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("job-7");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("lock"), b"bytes").unwrap();
        let client = reqwest::Client::new();
        let http = super::HttpCaches {
            notice: &Default::default(),
            client: &client,
            server: &server.url,
            runner_id: 4,
            job: 7.into(),
            token: "token",
            workspace: &workspace,
            packing: Default::default(),
        };
        let pending = vec![
            ("first".into(), vec!["lock".into()]),
            ("last".into(), vec!["lock".into()]),
        ];
        let errors = http.save_pending(&pending).await;
        assert_eq!(server.requests(), 1);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "last");
        assert!(errors[0].1.is::<super::Canceled>(), "{}", errors[0].1);
    }

    #[tokio::test]
    async fn an_artifact_answered_with_413_is_told_from_another_failure() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("artifact.tar");
        tokio::fs::write(&archive, b"packed").await.unwrap();
        let client = reqwest::Client::new();
        let job = ClaimedJob::from(7);
        let of_a_proxy = "<html>413 Request Entity Too Large</html>";
        for (status, too_large) in [
            ("413 Payload Too Large", true),
            ("502 Bad Gateway", false),
            ("403 Forbidden", false),
        ] {
            let server = spawn_fake_server(status, of_a_proxy).await;
            let staged = stage_artifact(&client, &server.url, 1, job, "t", &archive).await;
            let published = publish_artifact_with_options(
                &client,
                &server.url,
                1,
                job,
                "t",
                "a",
                "p",
                None,
                false,
            )
            .await;
            for refused in [staged.unwrap_err(), published.unwrap_err()] {
                assert_eq!(refused.is::<AnsweredTooLarge>(), too_large, "{refused:#}");
                let said = refused.to_string();
                assert!(said.contains(status) && said.contains(of_a_proxy), "{said}");
            }
        }
    }

    /// A listener that owns its port and severs every accepted connection.
    /// This provokes a transport error without releasing an ephemeral port for
    /// another test process to claim first.
    async fn refusing_server_url() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        url
    }

    #[derive(Debug)]
    struct Layer {
        message: &'static str,
        source: Option<Box<Layer>>,
    }

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.message)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_deref()
                .map(|source| source as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn error_chain_keeps_the_causes_a_bare_display_would_drop() {
        let error = Layer {
            message: "error sending request",
            source: Some(Box::new(Layer {
                message: "tcp connect error",
                source: Some(Box::new(Layer {
                    message: "connection refused",
                    source: None,
                })),
            })),
        };

        assert_eq!(
            error_chain(&error),
            "error sending request: tcp connect error: connection refused"
        );
    }

    #[test]
    fn body_excerpt_names_an_empty_body_and_truncates_a_huge_one() {
        assert_eq!(body_excerpt("   \n "), "<empty body>");
        assert_eq!(body_excerpt("  token expired  "), "token expired");

        let excerpt = body_excerpt(&"x".repeat(MAX_LOGGED_BODY * 2));
        assert!(excerpt.ends_with("… (truncated)"), "{excerpt}");
        assert!(excerpt.len() < MAX_LOGGED_BODY * 2, "{}", excerpt.len());
    }

    #[test]
    fn a_log_within_the_ceiling_is_uploaded_untouched() {
        let log = "cargo build\n".repeat(4096);
        assert!(log.len() < LOG_UPLOAD_MAX_BYTES);
        assert!(matches!(
            trim_log_for_upload(&log, None),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(trim_log_for_upload(&log, None), log);
    }

    #[test]
    fn an_oversized_log_keeps_its_tail_under_the_ceiling_and_says_what_it_dropped() {
        // A multi-byte character on every line, so a naive byte cut would land
        // mid-character and panic rather than move to the next boundary.
        let line = "шаг компиляции завершён\n";
        let log = line.repeat(LOG_UPLOAD_MAX_BYTES / line.len() + 1024);
        assert!(log.len() > LOG_UPLOAD_MAX_BYTES);

        let trimmed = trim_log_for_upload(&log, None);
        assert!(
            trimmed.len() <= LOG_UPLOAD_MAX_BYTES,
            "the trimmed upload must fit the ceiling that caused the trim: {}",
            trimmed.len()
        );
        assert!(
            trimmed.starts_with("[plombir-git-runner] log truncated:"),
            "the loss has to be visible in the log the operator reads: {}",
            &trimmed[..trimmed.len().min(120)]
        );
        assert!(
            trimmed.contains(&format!("of {} bytes dropped", log.len())),
            "the notice names how much log there was"
        );
        assert!(
            trimmed.ends_with(line),
            "the tail is the half kept — that is where a failure's error lands"
        );
    }

    #[test]
    fn an_uncreatable_workspace_is_reported_with_its_path_and_the_tmpdir_knob() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the parent directory should be — the same shape
        // as an unwritable / occupied TMPDIR, without needing a hostile FS.
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"x").unwrap();
        let unpack_path = blocker.join("jobs").join("42");
        let archive = dir.path().join("empty.tar");
        std::fs::write(&archive, b"").unwrap();

        let error = unpack_archive_from_file(&archive, &unpack_path, "runner workspace")
            .expect_err("creating a workspace under a regular file must fail");

        let message = format!("{error:#}");
        assert!(
            message.contains(&unpack_path.display().to_string()),
            "{message}"
        );
        assert!(message.contains("TMPDIR"), "{message}");
    }

    #[test]
    fn a_corrupt_workspace_archive_is_reported_with_the_target_path() {
        let dir = tempfile::tempdir().unwrap();
        let unpack_path = dir.path().join("job-7");
        let archive = dir.path().join("garbage.tar");
        std::fs::write(&archive, b"this is not a tar archive").unwrap();

        let error = unpack_archive_from_file(&archive, &unpack_path, "runner workspace")
            .expect_err("a corrupt archive must not unpack");

        let message = format!("{error:#}");
        assert!(
            message.contains(&unpack_path.display().to_string()),
            "{message}"
        );
        assert!(message.contains("unpack runner workspace"), "{message}");
    }

    #[tokio::test]
    async fn upload_log_reports_a_rejected_upload_with_status_body_and_ids() {
        let server =
            spawn_fake_server("413 Payload Too Large", "log exceeds the 5 MiB limit").await;
        let (logs, _guard) = capture_logs();

        upload_log(
            &reqwest::Client::new(),
            &server.url,
            7,
            42,
            "token",
            "job output",
            None,
        )
        .await;

        let logs = logs.text();
        assert!(logs.contains("runner_id=7"), "{logs}");
        assert!(logs.contains("job_id=42"), "{logs}");
        assert!(logs.contains("413"), "{logs}");
        assert!(logs.contains("log exceeds the 5 MiB limit"), "{logs}");
        assert!(logs.contains("the job output is lost"), "{logs}");
    }

    #[tokio::test]
    async fn upload_log_retries_transient_failures_but_not_client_refusals() {
        let unavailable =
            spawn_fake_server("503 Service Unavailable", "temporarily unavailable").await;
        upload_log_within(
            &reqwest::Client::new(),
            &unavailable.url,
            7,
            ClaimedJob::from(42),
            "token",
            "complete log",
            Duration::from_secs(2),
        )
        .await;
        // At 0, 0.5 and 1.5 seconds.
        assert_eq!(unavailable.requests(), 3);

        let refused = spawn_fake_server("413 Payload Too Large", "too large").await;
        upload_log(
            &reqwest::Client::new(),
            &refused.url,
            7,
            42,
            "token",
            "complete log",
            None,
        )
        .await;
        assert_eq!(refused.requests(), 1);
    }

    #[tokio::test]
    async fn start_job_reports_an_unconfirmed_start_and_stays_silent_on_success() {
        let failing = spawn_fake_server("500 Internal Server Error", "database restarting").await;
        let (logs, _guard) = capture_logs();
        assert_eq!(
            start_job(&reqwest::Client::new(), &failing.url, 3, 9, "token").await,
            JobStart::Unconfirmed
        );
        let rejected = logs.text();
        assert!(rejected.contains("runner_id=3"), "{rejected}");
        assert!(rejected.contains("job_id=9"), "{rejected}");
        assert!(rejected.contains("database restarting"), "{rejected}");
        assert!(rejected.contains("not executed until"), "{rejected}");

        let accepting = spawn_fake_server("200 OK", "").await;
        let (logs, _guard) = capture_logs();
        assert_eq!(
            start_job(&reqwest::Client::new(), &accepting.url, 3, 9, "token").await,
            JobStart::Started
        );
        assert_eq!(logs.text(), "");
    }

    /// card_a0377b61860e: the server's "this job is no longer yours" is an
    /// instruction not to run it, not a lost report to log and ignore.
    #[tokio::test]
    async fn start_job_is_refused_for_a_job_the_server_disowns() {
        for (status_line, body) in [
            ("409 Conflict", "job is no longer active"),
            ("404 Not Found", "job not found"),
            ("401 Unauthorized", "invalid runner token"),
        ] {
            let server = spawn_fake_server(status_line, body).await;
            assert_eq!(
                start_job(&reqwest::Client::new(), &server.url, 3, 9, "token").await,
                JobStart::Refused,
                "{status_line}"
            );
        }
    }

    #[tokio::test]
    async fn job_liveness_reads_the_answer_and_never_mistakes_an_outage_for_a_cancel() {
        let client = reqwest::Client::new();
        for (status_line, body, expected) in [
            (
                "200 OK",
                r#"{"job_id":9,"status":"running","active":true}"#,
                JobLiveness::Active,
            ),
            (
                "200 OK",
                r#"{"job_id":9,"status":"canceled","active":false}"#,
                JobLiveness::Disowned,
            ),
            ("404 Not Found", "job not found", JobLiveness::Disowned),
            (
                "409 Conflict",
                "job is no longer active",
                JobLiveness::Disowned,
            ),
            ("503 Service Unavailable", "busy", JobLiveness::Unknown),
            ("200 OK", "not json", JobLiveness::Unknown),
        ] {
            let server = spawn_fake_server(status_line, body).await;
            assert_eq!(
                job_liveness(&client, &server.url, 3, 9, "token").await,
                expected,
                "{status_line} {body}"
            );
        }
        let refusing = refusing_server_url().await;
        assert_eq!(
            job_liveness(&client, &refusing, 3, 9, "token").await,
            JobLiveness::Unknown
        );
    }

    /// A `409` from `finish` is the server having settled the job already — the
    /// runner's own cancel path ends here on purpose — and the same transaction
    /// put the runner back to `online`. It is neither retried nor reported as a
    /// job stuck `running`.
    #[tokio::test]
    async fn finish_job_takes_a_conflict_as_already_settled() {
        let server = spawn_fake_server("409 Conflict", "job already settled").await;
        let (logs, _guard) = capture_logs();

        finish_job(
            &reqwest::Client::new(),
            &server.url,
            4,
            77,
            "token",
            "failure",
            -1,
        )
        .await;

        assert_eq!(server.requests(), 1);
        assert_eq!(
            logs.text(),
            "",
            "a settled job was reported as a lost finish"
        );
    }

    #[tokio::test]
    async fn send_heartbeat_reports_a_transport_failure_with_the_runner_id() {
        let url = refusing_server_url().await;
        let (logs, _guard) = capture_logs();

        send_heartbeat(&reqwest::Client::new(), &url, 5, "token", None).await;

        let logs = logs.text();
        assert!(logs.contains("runner_id=5"), "{logs}");
        assert!(logs.contains("transport error"), "{logs}");
        assert!(logs.contains("mark this runner offline"), "{logs}");
    }

    #[tokio::test]
    async fn a_finish_is_repeated_through_an_outage_and_a_lost_one_names_its_job() {
        let server = spawn_fake_server("500 Internal Server Error", "database is locked").await;
        let (logs, _guard) = capture_logs();
        let job = ClaimedJob {
            id: 77,
            attempt: Some(2),
        };

        let client = reqwest::Client::new();
        let end = JobEnd {
            status: "success",
            exit_code: 0,
            outputs: Default::default(),
        };
        let request = finish_request(
            &client,
            &server.url,
            4,
            job,
            "token",
            &end,
            FINISH_JOB_TIMEOUT,
        );
        let sent = request().build().unwrap();
        assert_eq!(sent.headers()["x-plombir-git-job-attempt"], "2");
        report_end_within(4, job, Duration::from_secs(2), request).await;

        assert_eq!(server.requests(), 3);
        let logs = logs.text();
        assert!(logs.contains("retrying in"), "{logs}");
        assert!(logs.contains("job_id=77"), "{logs}");
        assert!(logs.contains("database is locked"), "{logs}");
        assert!(logs.contains("as lost by its runner"), "{logs}");
    }

    #[tokio::test]
    async fn finish_job_does_not_retry_a_client_error() {
        let server = spawn_fake_server("404 Not Found", "unknown runner").await;
        let (logs, _guard) = capture_logs();

        finish_job(
            &reqwest::Client::new(),
            &server.url,
            4,
            77,
            "token",
            "failure",
            1,
        )
        .await;

        assert_eq!(server.requests(), 1);
        let logs = logs.text();
        assert!(logs.contains("unknown runner"), "{logs}");
        assert!(!logs.contains("retrying in"), "{logs}");
    }
}

#[cfg(test)]
mod archive_upload_tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::save_cache;

    /// One recorded request: the raw head, and the body the head declared.
    struct Recorded {
        head: String,
        body: Vec<u8>,
    }

    struct RecordingServer {
        url: String,
        seen: Arc<Mutex<Vec<Recorded>>>,
    }

    impl RecordingServer {
        fn requests(&self) -> std::sync::MutexGuard<'_, Vec<Recorded>> {
            self.seen.lock().unwrap()
        }
    }

    /// A socket that reads one whole request and answers `204`, keeping what it
    /// read. The workspace carries no HTTP-mock dependency, and this only needs
    /// to see the bytes the runner actually put on the wire.
    async fn spawn_recording_server() -> RecordingServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    loop {
                        let Ok(read) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        let Some(head_end) = buf
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|at| at + 4)
                        else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                        let declared = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() < head_end + declared {
                            continue;
                        }
                        recorded.lock().unwrap().push(Recorded {
                            head,
                            body: buf[head_end..head_end + declared].to_vec(),
                        });
                        break;
                    }
                    let reply: &[u8] = if buf.starts_with(b"GET ") {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    if stream.write_all(reply).await.is_err() {
                        // The client hung up before reading the reply — the
                        // request this server exists to record is already in.
                    }
                });
            }
        });
        RecordingServer { url, seen }
    }

    fn of_size(most: Option<u64>) -> super::PackingLimits {
        super::PackingLimits {
            most,
            ..Default::default()
        }
    }

    /// The thread that packs is told when nobody waits for it any more, and takes
    /// what it has written so far with it.
    #[tokio::test]
    async fn a_packing_nobody_waits_for_ends_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("cache.tar");
        let limits = super::PackingLimits {
            deadline: rg_process::packing::Deadline::of_a_job(1),
            ..Default::default()
        };
        let (ended, end) = tokio::sync::oneshot::channel();
        let client = reqwest::Client::new();
        let about = (&client, "http://127.0.0.1:9", 4, 7.into(), "token");
        let late = limits
            .pack(about, &archive, move |archive, _, stop| {
                std::fs::write(archive, b"half").unwrap();
                let started = std::time::Instant::now();
                while stop.check().is_ok() && started.elapsed().as_secs() < 30 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                ended.send(stop.check().is_err()).unwrap();
                stop.check().map_err(anyhow::Error::from)
            })
            .await
            .unwrap_err();
        assert!(late.is::<rg_process::packing::OutOfTime>(), "{late:#}");
        assert!(end.await.unwrap(), "the thread went on by itself");
        for _ in 0..500 {
            if !archive.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("half an archive was left behind");
    }

    #[tokio::test]
    async fn cache_wire_preserves_plain_keys_and_marks_encoded_ones() {
        let server = spawn_recording_server().await;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("job-7");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("dep"), b"data").unwrap();
        let client = reqwest::Client::new();
        for (key, encoded) in [
            ("build/linux: a+b%20", false),
            ("ключ", true),
            (" space ", true),
        ] {
            save_cache(
                &client,
                &server.url,
                4,
                7,
                "token",
                key,
                &["dep".into()],
                &workspace,
                of_size(None),
                &Default::default(),
            )
            .await
            .unwrap();
            let hit = super::restore_cache(
                &client,
                &server.url,
                4,
                7,
                "token",
                key,
                &workspace,
                &Default::default(),
            )
            .await
            .unwrap();
            assert!(!hit);
            let mut requests = server.requests();
            assert_eq!(requests.len(), 2);
            let wire = if encoded {
                urlencoding::encode(key).into_owned()
            } else {
                key.to_string()
            };
            for request in requests.drain(..) {
                assert!(
                    request
                        .head
                        .lines()
                        .any(|line| line == format!("x-cache-key: {wire}")),
                    "{}",
                    request.head
                );
                assert_eq!(
                    request.head.contains("x-plombir-git-cache-key-encoded: 1"),
                    encoded
                );
            }
        }
    }

    /// The archive travels as a length-declared stream off the disk.
    ///
    /// Two things are asserted together on purpose. The body must arrive whole —
    /// streaming a file is only worth anything if it is the same tar the buffer
    /// used to be — and it must carry a `Content-Length`, because a chunked body
    /// gives the route's transport ceiling nothing to refuse in advance: an
    /// over-ceiling upload would then have to travel in full before the server
    /// could say no.
    #[tokio::test]
    async fn a_saved_cache_is_streamed_with_its_length_declared() {
        let server = spawn_recording_server().await;
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().join("job-7");
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(workspace.join("target/dep.rlib"), b"cached-bytes").unwrap();

        save_cache(
            &reqwest::Client::new(),
            &server.url,
            4,
            7,
            "token",
            "deps-v1",
            &["target".to_string()],
            &workspace,
            of_size(None),
            &Default::default(),
        )
        .await
        .expect("the cache upload must succeed");

        let requests = server.requests();
        let request = requests.first().expect("the cache archive was not sent");
        let head = request.head.to_ascii_lowercase();
        assert!(
            head.contains(&format!("content-length: {}", request.body.len())),
            "the archive must declare its length: {}",
            request.head
        );
        assert!(
            !head.contains("transfer-encoding"),
            "a length-declared body must not also be chunked: {}",
            request.head
        );
        assert!(head.contains("x-cache-key: deps-v1"), "{}", request.head);

        let mut names = Vec::new();
        let mut archive = tar::Archive::new(std::io::Cursor::new(&request.body));
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            names.push(entry.path().unwrap().display().to_string());
        }
        assert!(
            names.iter().any(|name| name.contains("dep.rlib")),
            "the streamed archive lost its contents: {names:?}"
        );

        assert!(
            !crate::workspace::cache_archive_path(&workspace).exists(),
            "the packed cache archive must not stay on the runner's disk"
        );
    }

    /// An archive past the limit never reaches the wire, and the runner says why
    /// in a sentence the job log can carry.
    #[tokio::test]
    async fn an_archive_past_the_limit_is_not_sent() {
        let server = spawn_recording_server().await;
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("job-7");
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(workspace.join("target/dep.rlib"), vec![0; 1024 * 1024]).unwrap();

        let error = save_cache(
            &reqwest::Client::new(),
            &server.url,
            4,
            7,
            "token",
            "deps-v1",
            &["target".to_string()],
            &workspace,
            of_size(Some(64 * 1024)),
            &Default::default(),
        )
        .await
        .expect_err("an archive past the limit must not be uploaded");

        assert!(
            rg_process::archive_limit::refusal(&error).is_some(),
            "{error:#}"
        );
        assert!(
            server.requests().is_empty(),
            "an archive the server would refuse was still put on the wire"
        );
        assert!(!crate::workspace::cache_archive_path(&workspace).exists());
    }

    /// The limit is on the writing: what does not fit is never on the disk.
    #[test]
    fn an_archive_past_its_limit_is_not_written_to_its_end() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("job-7");
        std::fs::create_dir_all(workspace.join("out")).unwrap();
        std::fs::write(workspace.join("out/large"), vec![0; 4 * 1024 * 1024]).unwrap();
        let archive = root.path().join("archive.tar");
        let paths = ["out".to_string()];
        let most = 64 * 1024;

        let of_a_cache = super::pack_cache_archive(
            &workspace,
            &paths,
            &archive,
            Some(most),
            &Default::default(),
            &Default::default(),
        );
        assert!(rg_process::archive_limit::refusal(&of_a_cache.unwrap_err()).is_some());
        assert!(std::fs::metadata(&archive).unwrap().len() <= most);

        let of_an_artifact = crate::executor::pack_artifact(
            &workspace,
            &paths,
            &archive,
            Some(most),
            &Default::default(),
        );
        assert!(rg_process::archive_limit::refusal(&of_an_artifact.unwrap_err()).is_some());
        assert!(std::fs::metadata(&archive).unwrap().len() <= most);

        let len = super::pack_cache_archive(
            &workspace,
            &paths,
            &archive,
            None,
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert!(len > 4 * 1024 * 1024);
        assert_eq!(std::fs::metadata(&archive).unwrap().len(), len);
    }
}

#[cfg(test)]
mod archive_download_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{restore_cache, spool_response_body};

    /// Peak resident-set size of this process so far, in bytes.
    ///
    /// The *peak*, not the current one: a body that was collected and then
    /// dropped is back off the books by the time the call returns — a large
    /// allocation goes back to the kernel on free — so a snapshot taken
    /// afterwards cannot tell "buffered 256 MiB and released it" from "streamed
    /// 1 MiB at a time onto disk". `VmHWM` is the high-water mark, which is
    /// exactly the number a buffering regression moves. nextest runs every
    /// test in its own process, so the mark belongs to this test alone.
    fn peak_resident_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))?
            .strip_prefix("VmHWM:")?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    /// Drain one HTTP request head off the socket so the client always sees a
    /// reply, discarding the body (there is none on the download routes this
    /// suite fakes).
    async fn drain_request_head(stream: &mut tokio::net::TcpStream) -> std::io::Result<()> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..read]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                return Ok(());
            }
        }
    }

    /// Answer every request with `total_bytes` bytes of `fill`, declared as
    /// `advertised_len` in `Content-Length` and pushed to the socket in
    /// `chunk_bytes` writes. Generates the body on the fly rather than holding
    /// it, so the fake server itself does not grow the process — the memory
    /// growth the VmHWM test measures then belongs to the code under test.
    async fn spawn_filler_download_server(
        total_bytes: usize,
        chunk_bytes: usize,
        advertised_len: usize,
        fill: u8,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if drain_request_head(&mut stream).await.is_err() {
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\nContent-Length: \
                         {advertised_len}\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let chunk = vec![fill; chunk_bytes];
                    let mut sent = 0;
                    while sent < total_bytes {
                        let want = (total_bytes - sent).min(chunk_bytes);
                        if stream.write_all(&chunk[..want]).await.is_err() {
                            return;
                        }
                        sent += want;
                    }
                    if stream.shutdown().await.is_err() {
                        // The client hung up before reading the reply — the
                        // response this server exists to serve is already out.
                    }
                });
            }
        });
        url
    }

    /// Answer every request with `payload` verbatim, declared as its own length
    /// in `Content-Length`. Sized for parity tests where a real tar has to
    /// arrive byte-identical on the other side.
    async fn spawn_payload_download_server(payload: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let payload = std::sync::Arc::new(payload);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let payload = std::sync::Arc::clone(&payload);
                tokio::spawn(async move {
                    if drain_request_head(&mut stream).await.is_err() {
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    if stream.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    if stream.write_all(&payload).await.is_err() {
                        return;
                    }
                    if stream.shutdown().await.is_err() {
                        // The client hung up before reading the reply — the
                        // response this server exists to serve is already out.
                    }
                });
            }
        });
        url
    }

    /// The measurement the fix exists for: spooling a cache-sized download must
    /// not grow the runner's peak RSS by the cache size. Same idea as the
    /// upload-side test and the `file_body_streams_a_large_file_without_...`
    /// test on the server side — the peak, because a `Vec` that was collected
    /// and then dropped is back off the books by the time the call returns.
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "reads VmHWM from /proc/self/status"
    )]
    #[tokio::test]
    async fn a_streamed_download_does_not_grow_the_process_by_its_own_size() {
        const CHUNK: usize = 1024 * 1024;
        const CHUNKS: usize = 256;
        const TOTAL: usize = CHUNK * CHUNKS;

        let url = spawn_filler_download_server(TOTAL, CHUNK, TOTAL, b'x').await;
        let response = reqwest::Client::new()
            .get(&url)
            .send()
            .await
            .expect("connect to the fake download server");
        assert!(response.status().is_success());

        let spool_dir = tempfile::tempdir().unwrap();
        let spool = spool_dir.path().join("cache.download.tar");

        let before = peak_resident_bytes().expect("no /proc/self/status to measure against");
        let written = spool_response_body(response, &spool, "cache")
            .await
            .expect("spool must succeed");
        let after = peak_resident_bytes().expect("no /proc/self/status to measure against");

        assert_eq!(
            written as usize, TOTAL,
            "the spool must carry every byte the server sent"
        );
        let spooled = std::fs::metadata(&spool).unwrap().len();
        assert_eq!(spooled as usize, TOTAL, "the spool file must be complete");

        let grew = after.saturating_sub(before);
        let ceiling = (TOTAL / 4) as u64;
        assert!(
            grew < ceiling,
            "streaming a {TOTAL}-byte body grew VmHWM by {grew} bytes, over the {ceiling}-byte \
             ceiling; a buffering regression would grow the process by the full body size."
        );
    }

    /// A server that declares more bytes than it sends must be rejected, and
    /// the failure must reach the caller through the "download stream failed"
    /// channel — not a silent short read. A silent short read would look like
    /// a valid short tar to `unpack`, quietly omitting the entries that never
    /// arrived.
    ///
    /// reqwest itself refuses a short body against `Content-Length`, so the
    /// error surfaces from `bytes_stream()` and our own tail check
    /// (`declared != written`) is the second net: if reqwest ever stopped
    /// enforcing this the helper still would, on the same wording.
    #[tokio::test]
    async fn a_truncated_response_is_refused_rather_than_landing_as_a_short_body() {
        let url = spawn_filler_download_server(64, 32, 200, b'y').await;
        let response = reqwest::Client::new()
            .get(&url)
            .send()
            .await
            .expect("connect to the fake download server");
        assert!(response.status().is_success());
        let spool_dir = tempfile::tempdir().unwrap();
        let spool = spool_dir.path().join("cache.download.tar");

        let error = spool_response_body(response, &spool, "cache")
            .await
            .expect_err("a body shorter than its declared length must fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("cache download"),
            "the refusal must name the download it came from: {rendered}"
        );
    }

    /// End-to-end: a real tar served with the correct `Content-Length` is
    /// spooled off the response, unpacked into the workspace, and every
    /// original file lands byte-identical. The parity check the buffering
    /// tests could take for granted — a streaming path that reorders or drops
    /// bytes is worse than a buffering one.
    #[tokio::test]
    async fn a_cache_download_unpacks_a_tar_streamed_off_the_wire() {
        let source_dir = tempfile::tempdir().unwrap();
        std::fs::write(source_dir.path().join("alpha.txt"), b"alpha-content").unwrap();
        std::fs::write(source_dir.path().join("beta.txt"), b"beta-content-2").unwrap();

        let mut buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut buf);
            builder
                .append_path_with_name(source_dir.path().join("alpha.txt"), "alpha.txt")
                .unwrap();
            builder
                .append_path_with_name(source_dir.path().join("beta.txt"), "beta.txt")
                .unwrap();
            builder.into_inner().unwrap();
        }

        let url = spawn_payload_download_server(buf).await;

        let workspace_root = tempfile::tempdir().unwrap();
        let workspace = workspace_root.path().join("job-42");
        std::fs::create_dir_all(&workspace).unwrap();

        let restored = restore_cache(
            &reqwest::Client::new(),
            &url,
            /* runner_id */ 3,
            /* job_id */ 42,
            "token",
            "deps-v1",
            &workspace,
            &Default::default(),
        )
        .await
        .expect("cache restore must succeed");
        assert!(
            restored,
            "the server answered 200 so restore must report `true`"
        );

        let alpha = std::fs::read(workspace.join("alpha.txt")).unwrap();
        let beta = std::fs::read(workspace.join("beta.txt")).unwrap();
        assert_eq!(alpha, b"alpha-content");
        assert_eq!(beta, b"beta-content-2");

        // The spool lives beside the workspace and is cleaned up on every
        // exit path — a leaked archive here would double the disk footprint
        // of every successful cache restore.
        assert!(
            !crate::workspace::cache_download_spool_path(&workspace).exists(),
            "the download spool must not stay on the runner's disk"
        );
    }

    /// A cache is whatever a job packed. One that takes too much memory to unpack
    /// is not restored, and the error the runner logs says why.
    #[tokio::test]
    async fn a_cache_with_a_name_of_megabytes_is_not_unpacked() {
        let mut said = tar::Header::new_gnu();
        said.set_entry_type(tar::EntryType::GNULongName);
        said.set_size(32 * 1024 * 1024);
        said.set_cksum();
        let mut archive = said.as_bytes().to_vec();
        archive.resize(archive.len() + 32 * 1024 * 1024, b'a');
        let url = spawn_payload_download_server(archive).await;
        let workspace_root = tempfile::tempdir().unwrap();
        let workspace = workspace_root.path().join("job-42");

        let error = restore_cache(
            &reqwest::Client::new(),
            &url,
            /* runner_id */ 3,
            /* job_id */ 42,
            "token",
            "deps-v1",
            &workspace,
            &Default::default(),
        )
        .await
        .expect_err("a name of megabytes");
        let error = format!("{error:#}");
        assert!(error.contains("before its content"), "{error}");
        assert!(!crate::workspace::cache_download_spool_path(&workspace).exists());
    }
}

#[cfg(test)]
mod live_log_upload_tests {
    use std::sync::{Arc, Mutex};

    use rg_process::live_log::LiveSink as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{LiveLogUpload, LIVE_LOG_CUT_HEADER, LIVE_LOG_SEQ_HEADER};

    /// Answers the first `refusals` requests `503` and every later one `200`, recording
    /// each request's piece number, whether it says that the log was cut, and body.
    async fn flaky_server(refusals: usize) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                let (head, body) = loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break (String::new(), String::new());
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let head = text[..end].to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + length {
                        break (head, text[end + 4..end + 4 + length].to_string());
                    }
                };
                let seq = head
                    .lines()
                    .find_map(|line| line.strip_prefix(&format!("{LIVE_LOG_SEQ_HEADER}:")))
                    .map(|value| value.trim().to_string())
                    .unwrap_or_default();
                let cut = head.contains(LIVE_LOG_CUT_HEADER);
                let seq = if cut { format!("{seq}, cut") } else { seq };
                let first = {
                    let mut seen = recorded.lock().unwrap();
                    seen.push((seq, body));
                    seen.len() <= refusals
                };
                let status = if first {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                if stream.write_all(response.as_bytes()).await.is_err() {
                    continue;
                }
                if stream.shutdown().await.is_err() {
                    // The client closed first; it already has the answer.
                }
            }
        });
        (url, seen)
    }

    /// card_e925c7cedd46: a piece the server did not answer is sent again
    /// under the same number — which is what lets the server write it once —
    /// and only an answered piece moves the number on.
    #[tokio::test]
    async fn a_retried_piece_keeps_its_number_and_an_answered_one_moves_it_on() {
        let (server, seen) = flaky_server(1).await;
        let client = reqwest::Client::new();
        let (_live, receiver) = rg_process::live_log::LiveOutput::channel();
        let mut upload = LiveLogUpload::new(&client, &server, 7, 11, "token", receiver.job());
        assert!(upload.send("first piece\n".into()).await);
        assert!(upload.send("second piece\n".into()).await);
        // W18L-R6: nothing follows, and the server is told.
        upload.end("why\n".into()).await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                ("0".to_string(), "first piece\n".to_string()),
                ("0".to_string(), "first piece\n".to_string()),
                ("1".to_string(), "second piece\n".to_string()),
                ("2, cut".to_string(), "why\n".to_string()),
            ]
        );
    }

    /// card_c9fba9c95ece: a piece waits for the server as long as the job goes on,
    /// and no longer: the end of the job is told after it.
    #[tokio::test]
    async fn a_piece_is_given_up_only_once_the_job_is_over() {
        let client = reqwest::Client::new();
        let (live, receiver) = rg_process::live_log::LiveOutput::channel();
        let (server, seen) = flaky_server(4).await;
        let mut upload = LiveLogUpload::new(&client, &server, 7, 11, "token", receiver.job());
        assert!(upload.send("a piece\n".into()).await);
        assert_eq!(seen.lock().unwrap().len(), 5);

        let (server, seen) = flaky_server(usize::MAX).await;
        let mut upload = LiveLogUpload::new(&client, &server, 7, 11, "token", receiver.job());
        let ends = async {
            while seen.lock().unwrap().len() < 4 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            drop(live);
            tokio::time::Instant::now()
        };
        let (sent, ended) = tokio::join!(upload.send("a piece\n".into()), ends);
        assert!(!sent);
        assert!(ended.elapsed() < std::time::Duration::from_secs(2));
    }
}
