//! card_874068a11b6d: a job its runner lost ends, with the reason, and is not
//! run a second time.
//!
//! A runner killed in the middle of a job (`kill -9`, the OOM killer) comes
//! back without it. Its heartbeat used to refresh every job the server had
//! under its name, so the one nobody ran stayed `running` for good — and the
//! next ordinary stop of that runner handed it back to the queue, where a
//! deploy from days ago ran again. A finish that was lost while the server
//! restarted ended the same way.
//!
//! The runner names the jobs it holds, by the attempt it holds them for
//! (runner protocol 9); what follows is that contract over HTTP, and then the
//! real runner on the same server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use sea_orm::{ConnectionTrait, EntityTrait};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rg_http::hearing::Hearing;

use crate::common::{create_initialised_repo, register_full, spawn_test_app_with_db};

const PROTOCOL: &str = "x-plombir-git-runner-protocol";
const HELD_JOBS: &str = "x-plombir-git-runner-jobs";
const ATTEMPT: &str = "x-plombir-git-job-attempt";

/// How long a test waits for a state the runner has to reach on its own.
const SETTLE: Duration = Duration::from_secs(30);

pub(crate) struct Seeded {
    pub(crate) runner_id: i64,
    pub(crate) token: String,
    pub(crate) pipeline_id: i64,
    pub(crate) job_id: i64,
}

/// What a seeded job has besides its script.
#[derive(Default)]
struct Extras {
    /// It stores `out/` in the cache.
    cache: bool,
    /// It publishes `out/` as an artifact.
    artifact: bool,
    /// It is a job of one step, which runs the script.
    step: bool,
}

/// One pending job over a real commit, and a runner registered for it.
pub(crate) async fn seed(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
    script: &str,
) -> Seeded {
    seed_with(base, db, name, script, Extras::default()).await
}

async fn seed_with(
    base: &str,
    db: &rg_db::DatabaseConnection,
    name: &str,
    script: &str,
    extras: Extras,
) -> Seeded {
    let (owner_token, _) = register_full(base, name, &format!("{name}@example.test")).await;
    let repo_id = create_initialised_repo(base, &owner_token, name).await;
    let log = reqwest::Client::new()
        .get(format!("{base}/api/v1/repos/{name}/{name}/log"))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let sha = log["commits"][0]["sha"].as_str().unwrap().to_owned();
    let (runner, token) =
        rg_db::ops::runner_ops::register_runner(db, None, repo_id, name, "[]", None, None, None)
            .await
            .unwrap();
    let (pipeline_id, job_id) = pending_job(db, repo_id, &sha, script, extras).await;
    Seeded {
        runner_id: runner.id,
        token,
        pipeline_id,
        job_id,
    }
}

/// A pipeline of one pending job.
async fn pending_job(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    sha: &str,
    script: &str,
    extras: Extras,
) -> (i64, i64) {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "deploy", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        db,
        stage.id,
        "deploy",
        script,
        None,
        None,
        None,
        extras.cache.then_some("deploy-cache"),
        extras.cache.then_some(r#"["out"]"#),
        extras
            .artifact
            .then_some(r#"{"name":"bundle","paths":["out"]}"#),
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    if extras.step {
        rg_db::ops::pipeline_step_ops::create_job_steps(
            db,
            job.id,
            &serde_json::json!([{ "name": "Deploy", "run": script }]).to_string(),
            &["Deploy".to_string()],
        )
        .await
        .unwrap();
    }
    (pipeline.id, job.id)
}

impl Seeded {
    fn url(&self, base: &str, path: &str) -> String {
        format!("{base}/api/v1/runners/{}/{path}", self.runner_id)
    }

    /// Another pending job of the same repository, for the same runner.
    pub(crate) async fn next_job(&self, db: &rg_db::DatabaseConnection) -> Self {
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, self.pipeline_id)
            .await
            .unwrap()
            .unwrap();
        let (pipeline_id, job_id) = pending_job(
            db,
            pipeline.repo_id,
            &pipeline.commit_sha,
            "echo next",
            Extras::default(),
        )
        .await;
        Self {
            runner_id: self.runner_id,
            token: self.token.clone(),
            pipeline_id,
            job_id,
        }
    }

    /// Take the job and start it; the attempt it is.
    pub(crate) async fn begin(&self, base: &str) -> i64 {
        let polled = self.poll(base, "none").await.expect("the job");
        assert_eq!(polled["job_id"].as_i64(), Some(self.job_id));
        let attempt = polled["attempt"].as_i64().expect("the attempt");
        assert_eq!(
            self.report(base, "start", attempt, serde_json::json!({}))
                .await,
            StatusCode::OK
        );
        attempt
    }

    /// What a runner of protocol 9 sends when it asks for work or says it is
    /// alive, holding `held`.
    pub(crate) async fn call(
        &self,
        method: reqwest::Method,
        base: &str,
        path: &str,
        held: &str,
    ) -> reqwest::Response {
        reqwest::Client::new()
            .request(method, self.url(base, path))
            .bearer_auth(&self.token)
            .header(PROTOCOL, "9")
            .header(HELD_JOBS, held)
            .send()
            .await
            .unwrap()
    }

    /// Ask for work that is there. The answer comes as soon as the job is found,
    /// however long a busy machine takes to find it.
    pub(crate) async fn poll(&self, base: &str, held: &str) -> Option<serde_json::Value> {
        self.poll_for(base, held, 30).await
    }

    /// Ask for work where there is none: the answer takes all of the time.
    pub(crate) async fn poll_briefly(&self, base: &str, held: &str) -> Option<serde_json::Value> {
        self.poll_for(base, held, 1).await
    }

    pub(crate) async fn poll_for(
        &self,
        base: &str,
        held: &str,
        seconds: u8,
    ) -> Option<serde_json::Value> {
        let path = format!("jobs/poll?timeout={seconds}");
        let response = self.call(reqwest::Method::GET, base, &path, held).await;
        match response.status() {
            StatusCode::NO_CONTENT => None,
            status => {
                assert_eq!(status, StatusCode::OK);
                Some(response.json().await.unwrap())
            }
        }
    }

    async fn heartbeat(&self, base: &str, held: &str) {
        let response = self
            .call(reqwest::Method::POST, base, "heartbeat", held)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A report about the job, for the attempt the runner was handed.
    pub(crate) async fn report(
        &self,
        base: &str,
        path: &str,
        attempt: i64,
        body: serde_json::Value,
    ) -> StatusCode {
        reqwest::Client::new()
            .post(self.url(base, &format!("jobs/{}/{path}", self.job_id)))
            .bearer_auth(&self.token)
            .header(ATTEMPT, attempt.to_string())
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
    }

    pub(crate) async fn job(
        &self,
        db: &rg_db::DatabaseConnection,
    ) -> rg_db::entities::pipeline_job::Model {
        rg_db::ops::pipeline_ops::get_job(db, self.job_id)
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn pipeline_status(&self, db: &rg_db::DatabaseConnection) -> String {
        rg_db::ops::pipeline_ops::get_pipeline(db, self.pipeline_id)
            .await
            .unwrap()
            .unwrap()
            .status
    }

    /// Nothing has been heard about the job for five minutes. The runner
    /// itself was heard a moment ago.
    async fn job_unheard_of(&self, db: &rg_db::DatabaseConnection) {
        self.job_unheard_of_for(db, 5).await;
    }

    async fn job_unheard_of_for(&self, db: &rg_db::DatabaseConnection, minutes: i64) {
        let then = chrono::Utc::now().naive_utc() - chrono::Duration::minutes(minutes);
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET updated_at = '{}' WHERE id = {}",
            then.format("%Y-%m-%d %H:%M:%S"),
            self.job_id
        ))
        .await
        .unwrap();
    }

    async fn wait_for_job(&self, db: &rg_db::DatabaseConnection, status: &str) {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let job = self.job(db).await;
            if job.status == status {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the job never became `{status}`: it is `{}`",
                job.status
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// What the runner watchdog hears, without the time it takes.
struct Watchdog {
    hearing: Hearing,
    now: std::time::Instant,
}

impl Watchdog {
    fn new() -> Self {
        Self {
            hearing: Hearing::default(),
            now: std::time::Instant::now(),
        }
    }

    /// Listen once more, ten seconds later, while runners speak to `write`.
    async fn listens(&mut self, db: &rg_db::DatabaseConnection, write: &rg_db::DatabaseConnection) {
        self.now += Duration::from_secs(10);
        self.hearing.listen(self.now, db, write).await;
    }

    async fn listens_through(
        &mut self,
        db: &rg_db::DatabaseConnection,
        write: &rg_db::DatabaseConnection,
        minutes: u32,
    ) {
        for _ in 0..minutes * 6 {
            self.listens(db, write).await;
        }
    }

    /// Hear for `minutes` whatever is said, and that after a first look.
    async fn listens_for(&mut self, db: &rg_db::DatabaseConnection, minutes: u32) {
        self.listens(db, db).await;
        self.listens_through(db, db, minutes).await;
    }
}

pub(crate) async fn job_log(db: &rg_db::DatabaseConnection, job_id: i64) -> String {
    rg_db::ops::pipeline_ops::get_job_log_slice(db, job_id, 0, 100_000)
        .await
        .unwrap()
        .and_then(|slice| slice.content)
        .unwrap_or_default()
}

/// The attempt a poll handed out; `fallback` for a server that names none.
fn attempt_of(polled: &serde_json::Value, fallback: i64) -> i64 {
    polled["attempt"].as_i64().unwrap_or(fallback)
}

#[tokio::test]
async fn a_running_job_its_runner_does_not_name_ends_with_the_reason_and_never_runs_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "lost-running", "echo deploy").await;
    let polled = seeded.poll(&base, "none").await.expect("the job");
    let attempt = attempt_of(&polled, 1);
    assert_eq!(
        seeded
            .report(&base, "start", attempt, serde_json::json!({}))
            .await,
        StatusCode::OK
    );

    // The process is killed here. The one that comes back holds nothing.
    seeded.job_unheard_of(&db).await;
    seeded.heartbeat(&base, "none").await;

    assert_eq!(
        seeded.job(&db).await.status,
        "failed",
        "the job nobody runs is still open"
    );
    assert!(seeded.job(&db).await.finished_at.is_some());
    assert_eq!(seeded.pipeline_status(&db).await, "failed");
    let log = job_log(&db, seeded.job_id).await;
    assert!(
        log.contains("the runner no longer has this job"),
        "the log does not say why the job ended: {log:?}"
    );

    // Neither asking for work nor an ordinary stop brings it back.
    assert!(seeded.poll_briefly(&base, "none").await.is_none());
    let stopped = seeded
        .call(reqwest::Method::POST, &base, "deregister", "none")
        .await;
    assert_eq!(stopped.status(), StatusCode::OK);
    assert!(seeded.poll_briefly(&base, "none").await.is_none());
    assert_eq!(seeded.job(&db).await.status, "failed");

    // And the killed process, if its report was only late, changes nothing.
    assert_eq!(
        seeded
            .report(
                &base,
                "finish",
                attempt,
                serde_json::json!({ "status": "success", "exit_code": 0 })
            )
            .await,
        StatusCode::CONFLICT
    );
    assert_eq!(seeded.pipeline_status(&db).await, "failed");
}

/// The answer to the poll was lost on the way: the runner never heard of the
/// job, so it never started it, and handing it out again runs it once.
#[tokio::test]
async fn a_job_whose_hand_out_was_lost_is_handed_out_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "lost-answer", "echo once").await;
    let lost = seeded.poll(&base, "none").await.expect("the job");
    assert!(
        seeded.poll_briefly(&base, "none").await.is_none(),
        "a job handed out a moment ago was handed out twice"
    );

    seeded.job_unheard_of(&db).await;
    let polled = seeded
        .poll(&base, "none")
        .await
        .expect("a job the runner never heard of is not offered again");
    assert_eq!(polled["job_id"].as_i64(), Some(seeded.job_id));

    // A start sent for the hand-out that was lost is not the new one's.
    assert_eq!(
        seeded
            .report(&base, "start", attempt_of(&lost, 1), serde_json::json!({}))
            .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(seeded.job(&db).await.status, "assigned");
    assert_eq!(
        seeded
            .report(
                &base,
                "start",
                attempt_of(&polled, 2),
                serde_json::json!({})
            )
            .await,
        StatusCode::OK
    );
}

/// The registration outlives a restart, so the process before it and the one
/// after it are the same runner to the server. Their reports are not.
#[tokio::test]
async fn a_late_report_of_the_previous_process_does_not_settle_the_new_attempt() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "late-report", "echo deploy").await;
    let first = attempt_of(&seeded.poll(&base, "none").await.expect("the job"), 1);
    seeded
        .report(&base, "start", first, serde_json::json!({}))
        .await;

    // Stopped on purpose, it names the job it interrupted and hands it back.
    let held = format!("{}/{first}", seeded.job_id);
    let stopped = seeded
        .call(reqwest::Method::POST, &base, "deregister", &held)
        .await;
    assert_eq!(stopped.status(), StatusCode::OK);
    assert_eq!(seeded.job(&db).await.status, "pending");

    let second = attempt_of(&seeded.poll(&base, "none").await.expect("the job"), 2);
    assert_eq!(
        seeded
            .report(&base, "start", second, serde_json::json!({}))
            .await,
        StatusCode::OK
    );
    let late = seeded
        .report(
            &base,
            "finish",
            first,
            serde_json::json!({ "status": "success", "exit_code": 0 }),
        )
        .await;
    assert_eq!(
        seeded.job(&db).await.status,
        "running",
        "a report about the first attempt settled the second"
    );
    assert_eq!(late, StatusCode::NOT_FOUND);
    assert_eq!(
        seeded
            .report(
                &base,
                "finish",
                second,
                serde_json::json!({ "status": "failed", "exit_code": 1 }),
            )
            .await,
        StatusCode::OK
    );
    assert_eq!(seeded.pipeline_status(&db).await, "failed");
}

/// A start whose answer was lost is sent again; the first one may arrive after
/// the job has already reported a step.
#[tokio::test]
async fn a_repeated_start_does_not_wipe_what_the_attempt_reported() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "start-twice", "echo flat").await;
    rg_db::ops::pipeline_step_ops::create_job_steps(
        &db,
        seeded.job_id,
        r#"[{"name":"Deploy","run":"echo deploy"}]"#,
        &["Deploy".to_string()],
    )
    .await
    .unwrap();
    let attempt = attempt_of(&seeded.poll(&base, "none").await.expect("the job"), 1);
    let start = || seeded.report(&base, "start", attempt, serde_json::json!({}));
    assert_eq!(start().await, StatusCode::OK);
    let started_at = seeded.job(&db).await.started_at;
    assert!(seeded
        .report(
            &base,
            "steps/1",
            attempt,
            serde_json::json!({ "status": "running" })
        )
        .await
        .is_success());

    assert_eq!(start().await, StatusCode::OK);
    let step = rg_db::ops::pipeline_step_ops::find_job_step(&db, seeded.job_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(step.status, "running", "the step's report was wiped");
    assert_eq!(seeded.job(&db).await.started_at, started_at);
}

/// Runners older than protocol 9 name nothing, and nothing changes for them.
#[tokio::test]
async fn a_runner_that_names_no_jobs_keeps_its_job_alive_by_its_heartbeat() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "old-runner", "echo deploy").await;
    let client = reqwest::Client::new();
    let polled = client
        .get(seeded.url(&base, "jobs/poll?timeout=30"))
        .bearer_auth(&seeded.token)
        .header(PROTOCOL, "8")
        .send()
        .await
        .unwrap();
    assert_eq!(polled.status(), StatusCode::OK);
    let post = |path: String| {
        client
            .post(seeded.url(&base, &path))
            .bearer_auth(&seeded.token)
            .json(&serde_json::json!({ "status": "success", "exit_code": 0 }))
            .send()
    };
    let job = format!("jobs/{}", seeded.job_id);
    assert_eq!(post(format!("{job}/start")).await.unwrap().status(), 200);

    seeded.job_unheard_of(&db).await;
    assert_eq!(post("heartbeat".to_string()).await.unwrap().status(), 200);
    let kept = seeded.job(&db).await;
    assert_eq!(kept.status, "running");
    assert!(
        kept.updated_at.unwrap() > chrono::Utc::now().naive_utc() - chrono::Duration::minutes(1)
    );
    assert_eq!(post(format!("{job}/finish")).await.unwrap().status(), 200);
    assert_eq!(seeded.pipeline_status(&db).await, "success");
}

/// card_4c392c81a2fd: the runner of v0.4.6 gave up on reporting a job that ended
/// while the server was down, and went back to asking for work. It runs one job
/// at a time, so by asking it says that it has none; its heartbeat went on
/// keeping the job `running` for as long as the runner lived.
#[tokio::test]
async fn a_runner_that_names_no_jobs_and_asks_for_work_has_let_go_of_its_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let lost = seed(&base, &db, "old-idle", "echo deploy").await;
    let client = reqwest::Client::new();
    let ask = |method: Method, path: String| {
        client
            .request(method, lost.url(&base, &path))
            .bearer_auth(&lost.token)
            .header(PROTOCOL, "8")
            .send()
    };
    let poll = |seconds: u8| ask(Method::GET, format!("jobs/poll?timeout={seconds}"));
    let about = |job: &Seeded, what: &str| format!("jobs/{}/{what}", job.job_id);
    assert_eq!(poll(30).await.unwrap().status(), StatusCode::OK);
    let started = ask(Method::POST, about(&lost, "start")).await.unwrap();
    assert_eq!(started.status(), StatusCode::OK);

    // A question about the job is a word about it, whoever else asks for work.
    let mut watchdog = Watchdog::new();
    lost.silent_for(&db, 11).await;
    watchdog.listens_for(&db, 11).await;
    let status = ask(Method::GET, about(&lost, "status")).await.unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    rg_http::sweep_stuck_jobs(&state, &watchdog.hearing).await;
    assert_eq!(lost.job(&db).await.status, "running");

    // It asks for work, and is alive, and says nothing about the job.
    lost.silent_for(&db, 11).await;
    assert_eq!(poll(5).await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(lost.runner_status(&db).await, "online");
    let beat = || ask(Method::POST, "heartbeat".to_string());
    assert_eq!(beat().await.unwrap().status(), StatusCode::OK);

    // Nor does it while it runs another one.
    let next = lost.next_job(&db).await;
    assert_eq!(poll(30).await.unwrap().status(), StatusCode::OK);
    let started = ask(Method::POST, about(&next, "start")).await.unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    next.job_unheard_of(&db).await;
    watchdog.listens_for(&db, 11).await;
    assert_eq!(beat().await.unwrap().status(), StatusCode::OK);

    // The watchdog has no use for what the jobs logged.
    crate::common::make_job_logs_unreadable(&db).await;
    rg_http::sweep_stuck_jobs(&state, &watchdog.hearing).await;
    crate::common::empty_job_logs(&db).await;
    assert_eq!(lost.job(&db).await.status, "failed");
    assert_eq!(lost.pipeline_status(&db).await, "failed");
    let log = job_log(&db, lost.job_id).await;
    assert!(log.contains("it is not run again by itself"), "{log:?}");
    let next = next.job(&db).await;
    assert_eq!(next.status, "running");
    assert!(
        next.updated_at.unwrap() > chrono::Utc::now().naive_utc() - chrono::Duration::minutes(1)
    );
}

/// Two processes of an old runner may share a registration. The one without a
/// job asks for work and sends its heartbeat, so the runner is never silent, and
/// what the other says about its job must count all the same.
#[tokio::test]
async fn what_a_runner_says_about_a_job_keeps_it_alive_whatever_else_the_runner_says() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let held = seed(&base, &db, "two-processes", "echo deploy").await;
    let client = reqwest::Client::new();
    let ask = |method: Method, path: String| {
        client
            .request(method, held.url(&base, &path))
            .bearer_auth(&held.token)
            .header(PROTOCOL, "8")
    };
    let job = format!("jobs/{}", held.job_id);
    let poll = |seconds: u8| ask(Method::GET, format!("jobs/poll?timeout={seconds}")).send();
    assert_eq!(poll(30).await.unwrap().status(), StatusCode::OK);
    let started = ask(Method::POST, format!("{job}/start")).send().await;
    assert_eq!(started.unwrap().status(), StatusCode::OK);

    for (what, word) in [
        ("status", ask(Method::GET, format!("{job}/status"))),
        (
            "a piece of the log",
            ask(Method::POST, format!("{job}/log"))
                .header("x-job-log-seq", "0")
                .body("building\n"),
        ),
    ] {
        // The other process: the runner has just been heard of.
        assert_eq!(poll(1).await.unwrap().status(), StatusCode::NO_CONTENT);
        let beat = ask(Method::POST, "heartbeat".to_string()).send().await;
        assert_eq!(beat.unwrap().status(), StatusCode::OK);
        held.job_unheard_of_for(&db, 11).await;
        let mut watchdog = Watchdog::new();
        watchdog.listens_for(&db, 11).await;

        assert_eq!(word.send().await.unwrap().status(), StatusCode::OK);
        rg_http::sweep_stuck_jobs(&state, &watchdog.hearing).await;
        let kept = held.job(&db).await;
        assert_eq!(kept.status, "running", "{what}");
        let minute_ago = chrono::Utc::now().naive_utc() - chrono::Duration::minutes(1);
        assert!(kept.updated_at.unwrap() > minute_ago, "{what}");
    }
}

// ── The real runner ─────────────────────────────────────────────

/// How a test server fails: it answers `503`, as one that is restarting behind
/// a proxy does, to the first `refusals` requests whose path ends in `path`.
struct Outage {
    path: &'static str,
    refusals: AtomicUsize,
    /// Every runner request that got through, in order.
    served: Mutex<Vec<String>>,
}

/// Counts one down, unless none is left.
fn take_one(left: &AtomicUsize) -> bool {
    let mut seen = left.load(Ordering::SeqCst);
    while seen > 0 {
        match left.compare_exchange(seen, seen - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => seen = now,
        }
    }
    false
}

async fn through_the_outage(
    axum::extract::State(outage): axum::extract::State<Arc<Outage>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path().to_owned();
    if path.ends_with(outage.path) && take_one(&outage.refusals) {
        return axum::response::IntoResponse::into_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    if path.starts_with("/api/v1/runners/") {
        outage.served.lock().unwrap().push(path);
    }
    next.run(request).await
}

async fn spawn_app_with_outage(
    path: &'static str,
    refusals: usize,
) -> (String, rg_db::DatabaseConnection, Arc<Outage>) {
    let outage = Arc::new(Outage {
        path,
        refusals: AtomicUsize::new(refusals),
        served: Mutex::new(Vec::new()),
    });
    let layer = axum::middleware::from_fn_with_state(outage.clone(), through_the_outage);
    let (base, db) = spawn_app_behind(|app| app.layer(layer)).await;
    (base, db, outage)
}

/// A test server whose router `wrap` has put something in front of.
async fn spawn_app_behind(
    wrap: impl FnOnce(axum::Router) -> axum::Router,
) -> (String, rg_db::DatabaseConnection) {
    let (db, dir) = crate::common::setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let app = wrap(rg_http::create_router_for_test(
        crate::common::build_test_app_state(db.clone(), repo_root),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;
    (format!("http://{addr}"), db)
}

/// Requests a test server takes and never answers, as one that has stalled does.
struct Stall {
    method: Method,
    path: &'static str,
    /// How many of them it still answers first.
    answers: AtomicUsize,
    stalled: AtomicUsize,
}

async fn through_the_stall(
    axum::extract::State(stall): axum::extract::State<Arc<Stall>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.method() == stall.method
        && request.uri().path().ends_with(stall.path)
        && !take_one(&stall.answers)
    {
        stall.stalled.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
    }
    next.run(request).await
}

struct Agent {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Agent {
    fn start(base: &str, seeded: &Seeded) -> Self {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(rg_runner::run_jobs_until_shutdown_checking_every(
            reqwest::Client::new(),
            base.to_owned(),
            seeded.runner_id,
            seeded.token.clone(),
            rg_runner::JobLimits::default(),
            async {
                drop(stopped.await);
            },
            Duration::from_millis(200),
        ));
        Self { stop, task }
    }

    /// Gone without a word to the server, as after a `kill -9`.
    async fn killed(self) {
        self.task.abort();
        drop(self.task.await);
    }

    async fn stopped(self) {
        self.stop.send(()).expect("the runner is still listening");
        tokio::time::timeout(SETTLE, self.task)
            .await
            .expect("the runner never returned from its stop path")
            .expect("the runner panicked");
    }
}

fn runs(file: &std::path::Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
}

/// The card's acceptance: the runner is killed in the middle of a job and
/// comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runner_killed_mid_job_comes_back_and_the_job_ends_without_running_again() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let ran = scratch.path().join("ran");
    let script = format!(
        "PATH=/usr/bin:/bin; echo run >> '{}'; exec sleep 120",
        ran.display()
    );
    let seeded = seed(&base, &db, "killed-runner", &script).await;

    let agent = Agent::start(&base, &seeded);
    let deadline = tokio::time::Instant::now() + SETTLE;
    while runs(&ran) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the job never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    agent.killed().await;
    assert_eq!(seeded.job(&db).await.status, "running");

    seeded.job_unheard_of(&db).await;
    let agent = Agent::start(&base, &seeded);
    seeded.wait_for_job(&db, "failed").await;
    assert_eq!(seeded.pipeline_status(&db).await, "failed");
    let log = job_log(&db, seeded.job_id).await;
    assert!(log.contains("the runner no longer has this job"), "{log:?}");

    agent.stopped().await;
    assert!(
        seeded.poll_briefly(&base, "none").await.is_none(),
        "an ordinary stop put the lost job back in the queue"
    );
    assert_eq!(runs(&ran), 1, "the job ran more than once");
}

/// The server restarts just as the job ends: more refusals than the three
/// attempts a runner used to make.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finish_is_reported_until_the_server_takes_it() {
    let (base, db, outage) = spawn_app_with_outage("/finish", 4).await;
    let scratch = tempfile::tempdir().unwrap();
    let ran = scratch.path().join("ran");
    let script = format!("PATH=/usr/bin:/bin; echo run >> '{}'", ran.display());
    let seeded = seed(&base, &db, "restarting-server", &script).await;

    let agent = Agent::start(&base, &seeded);
    seeded.wait_for_job(&db, "success").await;
    assert_eq!(outage.refusals.load(Ordering::SeqCst), 0);
    assert_eq!(seeded.pipeline_status(&db).await, "success");
    agent.stopped().await;
    assert_eq!(runs(&ran), 1);
}

/// A start the server did not confirm may still be the server's to hand to
/// somebody else, so the runner asks again before it does anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_not_executed_before_its_start_is_confirmed() {
    let (base, db, outage) = spawn_app_with_outage("/start", 2).await;
    let seeded = seed(&base, &db, "unconfirmed-start", "true").await;

    let agent = Agent::start(&base, &seeded);
    seeded.wait_for_job(&db, "success").await;
    agent.stopped().await;

    let job = format!("/jobs/{}/", seeded.job_id);
    let first = outage
        .served
        .lock()
        .unwrap()
        .iter()
        .find(|path| path.contains(&job))
        .cloned()
        .expect("the job was reported");
    assert!(
        first.ends_with("/start"),
        "the runner went ahead with a job whose start was refused: {first}"
    );
}

/// The job has run; only the server does not know yet. Handing it back would run
/// it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_that_has_run_is_not_handed_back_by_a_stop() {
    let (base, db, outage) = spawn_app_with_outage("/finish", usize::MAX).await;
    let scratch = tempfile::tempdir().unwrap();
    let ran = scratch.path().join("ran");
    let script = format!("PATH=/usr/bin:/bin; echo run >> '{}'", ran.display());
    let seeded = seed(&base, &db, "unheard-finish", &script).await;

    let agent = Agent::start(&base, &seeded);
    let deadline = tokio::time::Instant::now() + SETTLE;
    while outage.refusals.load(Ordering::SeqCst) == usize::MAX {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the runner never reported the end of the job"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    agent.stopped().await;

    assert_eq!(seeded.job(&db).await.status, "running");
    assert!(seeded.poll_briefly(&base, "none").await.is_none());
    assert_eq!(runs(&ran), 1);
}

/// W5B-L1: the script has ended, and the runner is still busy with what follows:
/// the end of its live log, the report of its last step, its cache, its
/// artifact. A stop in the middle of that is not a stop in the middle of the
/// deploy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_after_the_script_ended_does_not_run_it_again() {
    let mut left = Vec::new();
    for (name, method, path, answers, extras) in [
        ("stop-in-log", Method::POST, "/log", 0, Extras::default()),
        (
            "stop-in-step",
            Method::POST,
            "/steps/1",
            // That the step started.
            1,
            Extras {
                step: true,
                ..Extras::default()
            },
        ),
        (
            "stop-in-cache",
            Method::PUT,
            "/cache",
            0,
            Extras {
                cache: true,
                ..Extras::default()
            },
        ),
        (
            "stop-in-artifact",
            Method::PUT,
            "/artifacts/staging",
            0,
            Extras {
                artifact: true,
                ..Extras::default()
            },
        ),
    ] {
        let stall = Arc::new(Stall {
            method,
            path,
            answers: AtomicUsize::new(answers),
            stalled: AtomicUsize::new(0),
        });
        let layer = axum::middleware::from_fn_with_state(stall.clone(), through_the_stall);
        let (base, db) = spawn_app_behind(|app| app.layer(layer)).await;
        let scratch = tempfile::tempdir().unwrap();
        let ran = scratch.path().join("ran");
        let script = format!(
            "PATH=/usr/bin:/bin; mkdir -p out; echo built > out/bundle.txt; \
             echo run >> '{}'; echo deployed",
            ran.display()
        );
        let seeded = seed_with(&base, &db, name, &script, extras).await;

        let agent = Agent::start(&base, &seeded);
        let deadline = tokio::time::Instant::now() + SETTLE;
        while stall.stalled.load(Ordering::SeqCst) == 0 || runs(&ran) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the runner never came to {path}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The live log is sent while the script runs: let the shell exit.
        tokio::time::sleep(Duration::from_secs(1)).await;
        agent.stopped().await;

        left.push((path, seeded.job(&db).await.status));
        assert_eq!(runs(&ran), 1);
        assert_eq!(seeded.runner_status(&db).await, "offline");
    }
    assert_eq!(
        left,
        ["/log", "/steps/1", "/cache", "/artifacts/staging"]
            .map(|path| (path, "success".to_string())),
        "a job that had run went back to the queue"
    );
}

/// card_a1952ba0d806: nobody knows how far an interrupted job got, so it ends,
/// and running it again is a person's decision, as on GitHub.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_a_stop_interrupted_ends_with_the_reason_and_does_not_run_again() {
    for (name, step) in [("stop-in-script", false), ("stop-in-a-step", true)] {
        let (base, db) = spawn_test_app_with_db().await;
        let scratch = tempfile::tempdir().unwrap();
        let ran = scratch.path().join("ran");
        let script = format!(
            "PATH=/usr/bin:/bin; echo run >> '{}'; exec sleep 120",
            ran.display()
        );
        let extras = Extras {
            step,
            ..Extras::default()
        };
        let seeded = seed_with(&base, &db, name, &script, extras).await;

        let agent = Agent::start(&base, &seeded);
        let deadline = tokio::time::Instant::now() + SETTLE;
        while runs(&ran) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the job never started"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        agent.stopped().await;

        assert_eq!(seeded.job(&db).await.status, "failed", "{name}");
        assert_eq!(seeded.pipeline_status(&db).await, "failed", "{name}");
        assert_eq!(seeded.runner_status(&db).await, "offline", "{name}");
        let log = job_log(&db, seeded.job_id).await;
        assert!(log.contains("its runner was stopped"), "{name}: {log:?}");
        assert!(seeded.poll_briefly(&base, "none").await.is_none(), "{name}");
        assert_eq!(runs(&ran), 1, "{name}");
    }
}

/// Nothing of the job has run yet, so another runner may have it: a runner that
/// is updated loses no job it was only getting ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_whose_first_step_has_not_begun_goes_back_to_the_queue_with_a_stop() {
    for (name, step) in [("stop-before-script", false), ("stop-before-step", true)] {
        let stall = Arc::new(Stall {
            method: Method::GET,
            path: "/workspace",
            answers: AtomicUsize::new(0),
            stalled: AtomicUsize::new(0),
        });
        let layer = axum::middleware::from_fn_with_state(stall.clone(), through_the_stall);
        let (base, db) = spawn_app_behind(|app| app.layer(layer)).await;
        let extras = Extras {
            step,
            ..Extras::default()
        };
        let seeded = seed_with(&base, &db, name, "true", extras).await;

        let agent = Agent::start(&base, &seeded);
        let deadline = tokio::time::Instant::now() + SETTLE;
        while stall.stalled.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the runner never asked for the workspace"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(seeded.job(&db).await.status, "running", "{name}");
        agent.stopped().await;

        let job = seeded.job(&db).await;
        assert_eq!((job.status.as_str(), job.runner_id), ("pending", None));
        assert_eq!(seeded.runner_status(&db).await, "offline", "{name}");
    }
}

/// A list that cannot be read is no list: taking it for a shorter one would end
/// jobs that are running.
#[tokio::test]
async fn an_unreadable_list_of_jobs_is_refused_and_ends_nothing() {
    let (base, db) = spawn_test_app_with_db().await;
    let seeded = seed(&base, &db, "unreadable-list", "echo deploy").await;
    let polled = seeded.poll(&base, "none").await.expect("the job");
    let attempt = attempt_of(&polled, 1);
    seeded
        .report(&base, "start", attempt, serde_json::json!({}))
        .await;
    seeded.job_unheard_of(&db).await;
    let refused = seeded
        .call(reqwest::Method::POST, &base, "heartbeat", "7/one")
        .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(seeded.job(&db).await.status, "running");

    // Named, it is alive again however long nothing was heard of it.
    seeded
        .heartbeat(&base, &format!("{}/{attempt}", seeded.job_id))
        .await;
    seeded.heartbeat(&base, "none").await;
    assert_eq!(seeded.job(&db).await.status, "running");
}

// ── A runner that does not come back ────────────────────────────

impl Seeded {
    /// Nothing has been heard of the runner, or of its job, for `minutes`.
    async fn is_offline(&self, db: &rg_db::DatabaseConnection) {
        let sql = format!(
            "UPDATE runners SET status = 'offline' WHERE id = {}",
            self.runner_id
        );
        db.execute_unprepared(&sql).await.unwrap();
    }

    async fn silent_for(&self, db: &rg_db::DatabaseConnection, minutes: i64) {
        let then = (chrono::Utc::now().naive_utc() - chrono::Duration::minutes(minutes))
            .format("%Y-%m-%d %H:%M:%S");
        for sql in [
            format!(
                "UPDATE pipeline_jobs SET updated_at = '{then}' WHERE id = {}",
                self.job_id
            ),
            format!(
                "UPDATE runners SET last_seen_at = '{then}' WHERE id = {}",
                self.runner_id
            ),
        ] {
            db.execute_unprepared(&sql).await.unwrap();
        }
    }

    async fn runner_status(&self, db: &rg_db::DatabaseConnection) -> String {
        rg_db::ops::runner_ops::find_by_id(db, self.runner_id)
            .await
            .unwrap()
            .unwrap()
            .status
    }
}

/// It may be cut off rather than dead, and still running what it started.
#[tokio::test]
async fn a_silent_runner_loses_what_it_started_and_gives_back_what_it_did_not() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());

    let unstarted = seed(&base, &db, "silent-unstarted", "echo once").await;
    unstarted.poll(&base, "none").await.expect("the job");
    let started = seed(&base, &db, "silent-started", "echo deploy").await;
    let attempt = attempt_of(&started.poll(&base, "none").await.expect("the job"), 1);
    started
        .report(&base, "start", attempt, serde_json::json!({}))
        .await;
    unstarted.silent_for(&db, 3).await;
    started.silent_for(&db, 3).await;

    let mut watchdog = Watchdog::new();
    watchdog.listens_for(&db, 3).await;
    rg_http::retire_silent_runners(&state, &watchdog.hearing).await;

    assert_eq!(unstarted.job(&db).await.status, "pending");
    assert_eq!(unstarted.runner_status(&db).await, "offline");
    assert_eq!(started.job(&db).await.status, "failed");
    assert_eq!(started.pipeline_status(&db).await, "failed");
    assert_eq!(started.runner_status(&db).await, "offline");
    let log = job_log(&db, started.job_id).await;
    assert!(log.contains("its runner stopped answering"), "{log:?}");

    // Its connection is back: the result comes too late, and it says so.
    assert_eq!(
        started
            .report(
                &base,
                "finish",
                attempt,
                serde_json::json!({ "status": "success", "exit_code": 0 })
            )
            .await,
        StatusCode::CONFLICT
    );
}

/// card_cfca8288b50e: several runners are given up one after the other. One that
/// comes back while the job of another is being ended keeps its own running.
#[tokio::test]
async fn a_runner_that_comes_back_before_its_turn_keeps_its_job() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let gone = seed(&base, &db, "turn-gone", "echo deploy").await;
    let back = seed(&base, &db, "turn-back", "echo deploy").await;
    assert!(gone.runner_id < back.runner_id, "the first one is first");
    for seeded in [&gone, &back] {
        seeded.begin(&base).await;
        seeded.silent_for(&db, 30).await;
    }
    let mut watchdog = Watchdog::new();
    watchdog.listens_for(&db, 3).await;
    // What a heartbeat writes, at the moment the first job ends.
    db.execute_unprepared(&format!(
        "CREATE TRIGGER comes_back AFTER UPDATE OF status ON pipeline_jobs \
         WHEN NEW.id = {} AND NEW.status = 'failed' BEGIN \
         UPDATE pipeline_jobs SET updated_at = datetime('now') WHERE id = {}; \
         UPDATE runners SET last_seen_at = datetime('now') WHERE id = {}; END",
        gone.job_id, back.job_id, back.runner_id
    ))
    .await
    .unwrap();

    rg_http::retire_silent_runners(&state, &watchdog.hearing).await;

    assert_eq!(gone.job(&db).await.status, "failed");
    assert_eq!(gone.runner_status(&db).await, "offline");
    assert_eq!(back.job(&db).await.status, "running");
    assert_eq!(back.pipeline_status(&db).await, "running");
    assert_eq!(back.runner_status(&db).await, "busy");
}

/// card_cb86a7397c58: while the database takes no heartbeat, every runner looks
/// silent. That time is not theirs, and one that is there says so once it can.
/// One that is not loses its job after its whole time.
#[tokio::test]
async fn what_the_server_could_not_hear_is_no_silence_of_a_runner() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    // A database without tables takes no heartbeat.
    let broken = rg_db::sea_orm::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    for (name, heard_before) in [("outage", 1), ("outage-at-the-start", 0)] {
        let here = seed(&base, &db, &format!("{name}-here"), "echo deploy").await;
        let gone = seed(&base, &db, &format!("{name}-gone"), "echo deploy").await;
        let stopped = seed(&base, &db, &format!("{name}-stopped"), "echo deploy").await;
        for seeded in [&here, &gone, &stopped] {
            seeded.begin(&base).await;
            seeded.silent_for(&db, 30).await;
        }
        // Its job is all that is left to look at.
        stopped.is_offline(&db).await;
        let ended = async || {
            let mut ended = Vec::new();
            for (who, seeded) in [("here", &here), ("gone", &gone), ("stopped", &stopped)] {
                match seeded.job(&db).await.status.as_str() {
                    "running" => {}
                    "failed" => ended.push(who),
                    other => panic!("{name}, {who}: {other}"),
                }
            }
            ended
        };
        let mut watchdog = Watchdog::new();
        let sweep = async |watchdog: &Watchdog| {
            rg_http::sweep_stuck_jobs(&state, &watchdog.hearing).await;
            rg_http::retire_silent_runners(&state, &watchdog.hearing).await;
        };
        watchdog.listens_for(&db, heard_before).await;
        watchdog.listens_through(&db, &broken, 30).await;
        watchdog.listens(&db, &db).await;
        sweep(&watchdog).await;
        assert_eq!(
            ended().await,
            [""; 0],
            "{name}: nobody could say a word yet"
        );

        // Any other time than before is another word.
        here.silent_for(&db, 20).await;
        watchdog.listens_for(&db, 2).await;
        here.silent_for(&db, 15).await;
        sweep(&watchdog).await;
        assert_eq!(ended().await, ["gone"], "{name}");
        assert_eq!(gone.runner_status(&db).await, "offline", "{name}");
        assert_eq!(here.runner_status(&db).await, "busy", "{name}");

        watchdog.listens_for(&db, 8).await;
        here.silent_for(&db, 10).await;
        sweep(&watchdog).await;
        assert_eq!(ended().await, ["gone", "stopped"], "{name}");
        // Of no use to the next round.
        here.is_offline(&db).await;
    }
}

/// A runner that is stopped before the server took the end of its job is
/// `offline`, so only the sweep of stuck jobs still looks at that one.
#[tokio::test]
async fn a_started_job_nobody_reports_is_ended_by_the_sweep_and_not_requeued() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let seeded = seed(&base, &db, "stopped-unheard", "echo deploy").await;
    let attempt = attempt_of(&seeded.poll(&base, "none").await.expect("the job"), 1);
    seeded
        .report(&base, "start", attempt, serde_json::json!({}))
        .await;
    seeded
        .call(reqwest::Method::POST, &base, "deregister", "none")
        .await;
    assert_eq!(seeded.job(&db).await.status, "running");

    let mut watchdog = Watchdog::new();
    watchdog.listens_for(&db, 11).await;
    rg_http::sweep_stuck_jobs(&state, &watchdog.hearing).await;
    assert_eq!(seeded.job(&db).await.status, "failed");
    assert_eq!(seeded.pipeline_status(&db).await, "failed");
}

// ── What comes late ─────────────────────────────────────────────

/// A request about a job the server has let in and is reading the body of.
///
/// `100 Continue` is what it answers when its handler asks for the body, so by
/// then every check made ahead of the body is behind.
struct SlowUpload {
    connection: tokio::net::TcpStream,
    body: &'static str,
}

impl SlowUpload {
    async fn let_in(
        seeded: &Seeded,
        base: &str,
        (method, path): (&str, &str),
        attempt: i64,
        headers: &[(&str, &str)],
        body: &'static str,
    ) -> Self {
        let host = base.strip_prefix("http://").unwrap();
        let url = seeded.url(base, &format!("jobs/{}/{path}", seeded.job_id));
        let target = url.strip_prefix(base).unwrap();
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\
             authorization: Bearer {}\r\n{ATTEMPT}: {attempt}\r\n\
             content-length: {}\r\nexpect: 100-continue\r\n",
            seeded.token,
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut connection = tokio::net::TcpStream::connect(host).await.unwrap();
        connection.write_all(head.as_bytes()).await.unwrap();

        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            let byte = tokio::time::timeout(SETTLE, connection.read_u8())
                .await
                .expect("the server never asked for the body")
                .expect("the server hung up");
            answer.push(byte);
        }
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 100 "), "{path}: {answer}");
        Self { connection, body }
    }

    /// Send the body; the status the server answers.
    async fn complete(mut self) -> u16 {
        self.connection
            .write_all(self.body.as_bytes())
            .await
            .unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(SETTLE, self.connection.read_to_end(&mut answer))
            .await
            .expect("the server never answered")
            .unwrap();
        let answer = String::from_utf8_lossy(&answer);
        answer
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or_else(|| panic!("no status in {answer:?}"))
    }
}

/// W5B-L2: the attempt is checked before the body is read, and the body of a
/// log or a cache may take long enough for the same runner to stop, come back
/// and start the job again.
#[tokio::test]
async fn a_body_that_arrives_after_its_attempt_ended_changes_nothing_of_the_next() {
    let (base, db) = spawn_test_app_with_db().await;
    let extras = Extras {
        cache: true,
        artifact: true,
        step: true,
    };
    let seeded = seed_with(&base, &db, "slow-body", "echo deploy", extras).await;
    let first = seeded.begin(&base).await;
    let mut slow = Vec::new();
    type Upload<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'static str);
    let uploads: [Upload<'_>; 4] = [
        (
            "POST",
            "log",
            &[("x-job-log-mode", "replace")],
            "the first attempt",
        ),
        (
            "POST",
            "steps/1",
            &[("content-type", "application/json")],
            r#"{"status":"failure","conclusion":"failure","exit_code":1,"log":"the first attempt"}"#,
        ),
        (
            "PUT",
            "cache",
            &[("x-cache-key", "deploy-cache")],
            "the first attempt",
        ),
        ("PUT", "artifacts/staging", &[], "the first attempt"),
    ];
    for (method, path, headers, body) in uploads {
        slow.push((
            path,
            SlowUpload::let_in(&seeded, &base, (method, path), first, headers, body).await,
        ));
    }

    let held = format!("{}/{first}", seeded.job_id);
    seeded
        .call(reqwest::Method::POST, &base, "deregister", &held)
        .await;
    let second = seeded.begin(&base).await;
    assert_ne!(first, second);
    assert_eq!(
        seeded
            .report(
                &base,
                "steps/1",
                second,
                serde_json::json!({ "status": "running" })
            )
            .await,
        StatusCode::OK
    );
    let logged = reqwest::Client::new()
        .post(seeded.url(&base, &format!("jobs/{}/log", seeded.job_id)))
        .bearer_auth(&seeded.token)
        .header(ATTEMPT, second.to_string())
        .header("x-job-log-mode", "replace")
        .body("the second attempt")
        .send()
        .await
        .unwrap();
    assert_eq!(logged.status(), StatusCode::OK);
    let log = job_log(&db, seeded.job_id).await;
    assert!(log.contains("the second attempt"), "{log:?}");

    let mut answers = Vec::new();
    for (path, upload) in slow {
        answers.push((path, upload.complete().await));
    }
    assert_eq!(
        answers,
        ["log", "steps/1", "cache", "artifacts/staging"].map(|path| (path, 404)),
        "the body of the first attempt was taken for the second"
    );
    assert_eq!(job_log(&db, seeded.job_id).await, log);
    let steps = rg_db::ops::pipeline_step_ops::list_step_summaries(&db, &[seeded.job_id])
        .await
        .unwrap();
    assert_eq!(steps[0].status, "running");
    assert!(!steps[0].has_log);
    let cached = rg_db::entities::ci_cache_entry::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert!(cached.is_empty(), "{cached:?}");
}

/// The same window, and the job was canceled in it.
#[tokio::test]
async fn a_cache_that_arrives_after_its_job_was_canceled_is_not_stored() {
    let (base, db) = spawn_test_app_with_db().await;
    let extras = Extras {
        cache: true,
        ..Extras::default()
    };
    let seeded = seed_with(&base, &db, "slow-cache", "echo deploy", extras).await;
    let attempt = seeded.begin(&base).await;
    let upload = SlowUpload::let_in(
        &seeded,
        &base,
        ("PUT", "cache"),
        attempt,
        &[("x-cache-key", "deploy-cache")],
        "a canceled run",
    )
    .await;
    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, seeded.pipeline_id)
            .await
            .unwrap()
    );
    assert_eq!(upload.complete().await, 409);
    let cached = rg_db::entities::ci_cache_entry::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert!(cached.is_empty(), "{cached:?}");
}

/// Ask to publish the archive `job` has staged under a fixed name, and do `meanwhile`
/// while the server reads it for its digest. A pipe in place of the file is read for
/// as long as that takes.
async fn publish_while(
    base: &str,
    job: &Seeded,
    attempt: i64,
    archive: &std::path::Path,
    meanwhile: impl std::future::Future<Output = ()>,
) -> StatusCode {
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(archive)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo {}", archive.display());
    let read = async {
        let pipe = archive.to_path_buf();
        // Opened once the server has begun to read.
        let mut writer = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new().write(true).open(pipe).unwrap()
        })
        .await
        .unwrap();
        meanwhile.await;
        std::io::Write::write_all(&mut writer, b"what the job left").unwrap();
    };
    let publish = serde_json::json!({ "name": "bundle", "file_path": archive });
    let (answer, ()) = tokio::time::timeout(SETTLE, async {
        tokio::join!(job.report(base, "artifacts", attempt, publish), read)
    })
    .await
    .expect("the archive was not published from the pipe");
    answer
}

/// The bytes of an artifact are here already, and the job is canceled while the server
/// reads them for their digest. They go, but not a file that has taken their name
/// since: that one is of whoever has the job now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_whose_job_is_canceled_while_it_is_read_is_not_published() {
    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    for (name, replaced) in [("slow-digest", false), ("slow-digest-again", true)] {
        let extras = Extras {
            artifact: true,
            ..Extras::default()
        };
        let seeded = seed_with(&base, &db, name, "echo deploy", extras).await;
        let attempt = seeded.begin(&base).await;
        let staging = rg_core::artifact::staging_directory(&repo_root, seeded.job_id);
        let archive = staging.join("bundle.tar");
        let answer = publish_while(&base, &seeded, attempt, &archive, async {
            assert!(
                rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, seeded.pipeline_id)
                    .await
                    .unwrap()
            );
            if replaced {
                let another = staging.join("another");
                std::fs::write(&another, "of another attempt").unwrap();
                std::fs::rename(&another, &archive).unwrap();
            }
        })
        .await;
        assert_eq!(answer, StatusCode::CONFLICT, "{name}");
        if replaced {
            assert_eq!(
                std::fs::read_to_string(&archive).unwrap(),
                "of another attempt"
            );
        } else {
            assert!(!archive.exists(), "the archive nobody publishes was left");
        }
        let published = rg_db::ops::artifact_ops::list_by_pipeline(&db, seeded.pipeline_id)
            .await
            .unwrap();
        assert!(published.is_empty(), "{published:?}");
    }
}

/// The database does not answer when the server asks whether the job is still the
/// runner's. That says nothing of the job, so what it has sent stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_stays_when_its_job_could_not_be_looked_up() {
    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let extras = Extras {
        artifact: true,
        ..Extras::default()
    };
    let seeded = seed_with(&base, &db, "digest-outage", "echo deploy", extras).await;
    let attempt = seeded.begin(&base).await;
    let archive =
        rg_core::artifact::staging_directory(&repo_root, seeded.job_id).join("bundle.tar");
    let answer = publish_while(&base, &seeded, attempt, &archive, async {
        db.execute_unprepared("ALTER TABLE pipeline_jobs RENAME TO away")
            .await
            .unwrap();
    })
    .await;
    db.execute_unprepared("ALTER TABLE away RENAME TO pipeline_jobs")
        .await
        .unwrap();
    assert!(answer.is_server_error(), "{answer}");
    assert!(
        archive.exists(),
        "the archive of a job that goes on is gone"
    );

    std::fs::remove_file(&archive).unwrap();
    std::fs::write(&archive, "what the job left").unwrap();
    let publish = serde_json::json!({ "name": "bundle", "file_path": archive });
    let answer = seeded.report(&base, "artifacts", attempt, publish).await;
    assert_eq!(answer, StatusCode::CREATED);
}

/// W5B-L3: the server ended the job as lost, and the same runner is at the next
/// one when the process that had it reports after all.
#[tokio::test]
async fn a_late_finish_of_a_lost_job_leaves_the_job_and_its_busy_runner_alone() {
    let (base, db) = spawn_test_app_with_db().await;
    let lost = seed(&base, &db, "late-lost", "echo deploy").await;
    let attempt = lost.begin(&base).await;
    lost.job_unheard_of(&db).await;
    lost.heartbeat(&base, "none").await;
    assert_eq!(lost.job(&db).await.status, "failed");

    let next = lost.next_job(&db).await;
    let running = next.begin(&base).await;
    assert_eq!(next.runner_status(&db).await, "busy");

    for (status, exit_code) in [("success", 0), ("failed", 137)] {
        let answer = lost
            .report(
                &base,
                "finish",
                attempt,
                serde_json::json!({ "status": status, "exit_code": exit_code }),
            )
            .await;
        assert_eq!(
            next.runner_status(&db).await,
            "busy",
            "a late `{status}` of the lost job freed a runner that is running another"
        );
        let job = lost.job(&db).await;
        assert_eq!((job.status.as_str(), job.exit_code), ("failed", None));
        assert_eq!(answer, StatusCode::CONFLICT, "{status}");
    }

    // The job it is running ends as ever, a finish sent twice included.
    for _ in 0..2 {
        assert_eq!(
            next.report(
                &base,
                "finish",
                running,
                serde_json::json!({ "status": "failed", "exit_code": 1 }),
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(next.runner_status(&db).await, "online");
    }
}

/// The server gave the runner up. A report still on its way is not the runner
/// asking for work again.
#[tokio::test]
async fn a_late_finish_does_not_bring_an_offline_runner_back() {
    let (base, db) = spawn_test_app_with_db().await;
    let scratch = tempfile::tempdir().unwrap();
    let state = crate::common::build_test_app_state(db.clone(), scratch.path().to_path_buf());
    let seeded = seed(&base, &db, "late-offline", "echo deploy").await;
    let attempt = seeded.begin(&base).await;
    let mut watchdog = Watchdog::new();
    watchdog.listens_for(&db, 3).await;
    rg_http::retire_silent_runners(&state, &watchdog.hearing).await;
    assert_eq!(seeded.job(&db).await.status, "failed");
    assert_eq!(seeded.runner_status(&db).await, "offline");

    let answer = seeded
        .report(
            &base,
            "finish",
            attempt,
            serde_json::json!({ "status": "failed", "exit_code": 137 }),
        )
        .await;
    assert_eq!(seeded.runner_status(&db).await, "offline");
    assert_eq!(seeded.job(&db).await.exit_code, None);
    assert_eq!(answer, StatusCode::CONFLICT);
}

/// A server that can be stopped and started again at its address: nothing it kept
/// in memory is there afterwards.
#[derive(Clone, Default)]
struct Restarted(Arc<Mutex<Option<axum::Router>>>);

impl Restarted {
    fn start(&self, db: &rg_db::DatabaseConnection, repo_root: &std::path::Path) {
        let state = crate::common::build_test_app_state(db.clone(), repo_root.to_owned());
        *self.0.lock().unwrap() = Some(rg_http::create_router_for_test(state));
    }

    fn stop(&self) {
        *self.0.lock().unwrap() = None;
    }
}

async fn whichever_server_runs(
    axum::extract::State(server): axum::extract::State<Restarted>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use tower::ServiceExt as _;
    let running = server.0.lock().unwrap().clone();
    match running {
        Some(server) => server.oneshot(request).await.unwrap(),
        None => axum::response::IntoResponse::into_response(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// Wait for the live log of the job to hold `text`, the job still running.
async fn live_log_with(seeded: &Seeded, db: &rg_db::DatabaseConnection, text: &str) -> String {
    let deadline = tokio::time::Instant::now() + SETTLE;
    loop {
        let log = job_log(db, seeded.job_id).await;
        assert!(
            tokio::time::Instant::now() < deadline,
            "no `{text}` in the live log: {log}"
        );
        if log.contains(text) {
            assert_eq!(seeded.job(db).await.status, "running");
            return log;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A job that counts twice a second until the file `stop` is there.
fn counts_until(stop: &std::path::Path) -> String {
    format!(
        "PATH=/usr/bin:/bin; i=0; while [ ! -e '{}' ]; do i=$((i+1)); echo \"tick $i.\"; \
         sleep 0.5; done",
        stop.display()
    )
}

/// card_c9fba9c95ece: the job prints while the server restarts, for longer than the
/// runner used to try. The new server says why the live log stopped, while the job
/// goes on; it stopped without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_log_says_why_it_stopped_after_a_restart_under_a_job_that_prints() {
    let (db, dir) = crate::common::setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let server = Restarted::default();
    server.start(&db, &repo_root);
    let app = axum::Router::new()
        .fallback(whichever_server_runs)
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");

    let stop = dir.path().join("stop");
    let seeded = seed(&base, &db, "restarted", &counts_until(&stop)).await;
    let agent = Agent::start(&base, &seeded);
    live_log_with(&seeded, &db, "tick 2.").await;

    server.stop();
    tokio::time::sleep(Duration::from_secs(4)).await;
    server.start(&db, &repo_root);
    let why = "the live log cannot go on after an interruption";
    let log = live_log_with(&seeded, &db, why).await;
    assert_eq!(log.matches(why).count(), 1, "{log}");

    std::fs::write(&stop, "").unwrap();
    seeded.wait_for_job(&db, "success").await;
    let log = job_log(&db, seeded.job_id).await;
    assert!(!log.contains(why) && log.contains("tick 9."), "{log}");
    agent.stopped().await;
}

/// The server did not answer for a while and is the same one: the live log goes on,
/// with nothing left out of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_log_goes_on_after_an_outage() {
    // The first job of its database.
    let (base, db, _) = spawn_app_with_outage("/jobs/1/log", 5).await;
    let dir = tempfile::tempdir().unwrap();
    let stop = dir.path().join("stop");
    let seeded = seed(&base, &db, "outage", &counts_until(&stop)).await;
    assert_eq!(seeded.job_id, 1);
    let agent = Agent::start(&base, &seeded);
    let log = live_log_with(&seeded, &db, "tick 12.").await;
    for tick in 1..=12 {
        assert_eq!(log.matches(&format!("tick {tick}.")).count(), 1, "{log}");
    }
    std::fs::write(&stop, "").unwrap();
    seeded.wait_for_job(&db, "success").await;
    agent.stopped().await;
}

/// W20CI-N2: the server takes the first piece of a live log and never answers. The
/// job has ended well by then, and its timeout is not what ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_log_nobody_answers_does_not_fail_a_job_that_has_ended() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    let stalled = Arc::new(AtomicUsize::new(0));
    let seen = stalled.clone();
    let stall = move |request: axum::extract::Request, next: axum::middleware::Next| {
        let seen = seen.clone();
        async move {
            if request.headers().contains_key("x-job-log-seq") {
                seen.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            next.run(request).await
        }
    };
    let layer = axum::middleware::from_fn(stall);
    let (base, db) = spawn_app_behind(|app| app.layer(layer)).await;
    let script = "PATH=/usr/bin:/bin; echo began; sleep 1; echo ended";
    let seeded = seed(&base, &db, "unanswered", script).await;
    let mut row = seeded.job(&db).await.into_active_model();
    row.timeout_seconds = Set(Some(4));
    row.update(&db).await.unwrap();
    let agent = Agent::start(&base, &seeded);
    seeded.wait_for_job(&db, "success").await;
    assert_eq!(stalled.load(Ordering::SeqCst), 1);
    let log = job_log(&db, seeded.job_id).await;
    assert!(log.contains("began") && log.contains("ended"), "{log}");
    agent.stopped().await;
}

/// Every request of a runner asks for its job, and a job that runs again has the log of
/// its earlier attempt.
#[tokio::test]
async fn a_runner_is_answered_without_the_log_of_its_job_being_read() {
    let (base, db) = spawn_test_app_with_db().await;
    let job = seed(&base, &db, "unread", "echo deploy").await;
    crate::common::make_job_logs_unreadable(&db).await;

    let attempt = job.begin(&base).await;
    let held = format!("{}/{attempt}", job.job_id);
    job.heartbeat(&base, &held).await;
    // One that counts no attempts names the job in the address alone.
    let told = job
        .call(
            reqwest::Method::GET,
            &base,
            &format!("jobs/{}/status", job.job_id),
            &held,
        )
        .await;
    assert_eq!(told.status(), StatusCode::OK);
    crate::common::empty_job_logs(&db).await;
    assert_eq!(job.job(&db).await.status, "running");
}
