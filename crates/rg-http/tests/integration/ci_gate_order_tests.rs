//! card_6bb25e072b49: a gate opens when its stage is reached, not before.
//!
//! A pipeline waits for a person at one stage at a time, and a job of a stage
//! further on has the same status as the one it waits for. `/play` and
//! `/approve` compared the status of the job and of the pipeline, so the later
//! job was let through, and the stage in front of it was never asked for again.

use axum::http::StatusCode;
use rg_db::ops::{ci_environment_ops, pipeline_ops, runner_ops};
use sea_orm::ConnectionTrait;

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

/// The two ways a job waits for a person.
#[derive(Clone, Copy, Debug)]
enum Gate {
    Manual,
    Approval,
}

impl Gate {
    fn status(self) -> &'static str {
        match self {
            Gate::Manual => "manual",
            Gate::Approval => "waiting_approval",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Gate::Manual => "play",
            Gate::Approval => "approve",
        }
    }
}

struct Gated {
    base: String,
    db: rg_db::DatabaseConnection,
    owner: String,
    token: String,
    repo_id: i64,
    environment_id: i64,
    pipeline_id: i64,
    /// The jobs of every stage, in the order they were asked for.
    jobs: Vec<Vec<i64>>,
}

/// A pipeline as the server creates it: every job of every stage waits for a
/// person, and the pipeline waits at the first stage.
async fn gated(name: &str, gate: Gate, jobs_per_stage: &[usize]) -> Gated {
    let stages: Vec<_> = jobs_per_stage
        .iter()
        .map(|jobs| vec![Some(gate); *jobs])
        .collect();
    let (gated, stage_ids) = published(name, &stages).await;
    assert!(
        pipeline_ops::pause_initial_stage_at_manual(&gated.db, gated.pipeline_id, stage_ids[0])
            .await
            .expect("pause at the first stage"),
        "the pipeline must wait at its first stage"
    );
    gated
}

/// A pipeline as v0.4.6 left it, of stages with one job each. It gave every
/// stage that waits for a person the status of its gate, and the pipeline that
/// of the last of them, without looking whether the stages ahead had run.
async fn left_by_v0_4_6(name: &str, stages: &[Option<Gate>]) -> Gated {
    let of_one: Vec<_> = stages.iter().map(|gate| vec![*gate]).collect();
    let (gated, stage_ids) = published(name, &of_one).await;
    for (stage_id, gate) in stage_ids.iter().zip(stages) {
        let Some(gate) = gate else { continue };
        pipeline_ops::update_stage_status(&gated.db, *stage_id, gate.status(), None, None)
            .await
            .expect("park a stage");
        pipeline_ops::update_pipeline_status(
            &gated.db,
            gated.pipeline_id,
            gate.status(),
            None,
            None,
        )
        .await
        .expect("park the pipeline");
    }
    gated
}

/// A pipeline before it has been settled, and its stages. A job is given by what
/// it waits for, or `None` for one that a runner just takes.
async fn published(name: &str, wanted: &[Vec<Option<Gate>>]) -> (Gated, Vec<i64>) {
    let (base, db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, name, &format!("{name}@example.test")).await;
    let repo_id = create_repo(&base, &token, name).await;
    let environment = ci_environment_ops::create_with_approvers(
        &db,
        None,
        rg_db::entities::ci_environment::ActiveModel {
            repo_id: sea_orm::ActiveValue::Set(repo_id),
            name: sea_orm::ActiveValue::Set("production".to_string()),
            protected: sea_orm::ActiveValue::Set(true),
            required_approvals: sea_orm::ActiveValue::Set(1),
            allowed_approver_ids: sea_orm::ActiveValue::Set(None),
            created_at: sea_orm::ActiveValue::Set(chrono::Utc::now()),
            updated_at: sea_orm::ActiveValue::Set(chrono::Utc::now()),
            ..Default::default()
        },
        Vec::new(),
    )
    .await
    .expect("create the protected environment");

    let pipeline_id = pipeline_ops::create_pipeline(
        &db,
        repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create the pipeline")
    .id;
    let mut stages = Vec::new();
    let mut jobs = Vec::new();
    for (order, gates) in wanted.iter().enumerate() {
        let stage_id =
            pipeline_ops::create_stage(&db, pipeline_id, &format!("stage-{order}"), order as i32)
                .await
                .expect("create a stage")
                .id;
        let mut of_stage = Vec::new();
        for (index, gate) in gates.iter().enumerate() {
            let job_id = pipeline_ops::create_job(
                &db,
                stage_id,
                &format!("job-{order}-{index}"),
                "echo ok",
                None,
                None,
                None,
                None,
                None,
                None,
                false,
                None,
                matches!(gate, Some(Gate::Manual)).then_some("manual"),
                None,
            )
            .await
            .expect("create a job")
            .id;
            if matches!(gate, Some(Gate::Approval)) {
                ci_environment_ops::attach_job(&db, job_id, Some(&environment), "production")
                    .await
                    .expect("bind the job to the environment");
            }
            of_stage.push(job_id);
        }
        stages.push(stage_id);
        jobs.push(of_stage);
    }
    let gated = Gated {
        base,
        db,
        owner: name.to_string(),
        token,
        repo_id,
        environment_id: environment.id,
        pipeline_id,
        jobs,
    };
    (gated, stages)
}

impl Gated {
    fn url(&self) -> String {
        format!(
            "{}/api/v1/repos/{}/{}/pipelines/{}",
            self.base, self.owner, self.owner, self.pipeline_id
        )
    }

    async fn ask(&self, gate: Gate, job_id: i64) -> (StatusCode, String) {
        self.ask_as(Some(&self.token), gate, job_id).await
    }

    async fn ask_as(&self, token: Option<&str>, gate: Gate, job_id: i64) -> (StatusCode, String) {
        let url = format!("{}/jobs/{job_id}/{}", self.url(), gate.action());
        let mut request = reqwest::Client::new().post(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("ask to release the job");
        let status = response.status();
        (status, response.text().await.unwrap_or_default())
    }

    async fn read_as(&self, token: Option<&str>, path: &str) -> String {
        let mut request = reqwest::Client::new().get(format!("{}{path}", self.url()));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("read the pipeline");
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.expect("read the pipeline's body")
    }

    /// What the job says of its gate to the one who holds `token`, in the
    /// pipeline and by itself.
    async fn gate_of(&self, token: Option<&str>, job_id: i64) -> serde_json::Value {
        let read = |body: String| -> serde_json::Value {
            serde_json::from_str(&body).expect("the body is JSON")
        };
        let pipeline = read(self.read_as(token, "").await);
        let listed = pipeline["stages"]
            .as_array()
            .expect("the pipeline has stages")
            .iter()
            .flat_map(|stage| stage["jobs"].as_array().expect("a stage has jobs"))
            .find(|job| job["id"] == job_id)
            .expect("the job is in its pipeline");
        let job = read(self.read_as(token, &format!("/jobs/{job_id}")).await);
        assert_eq!(listed["gate"], job["gate"], "job {job_id}");
        listed["gate"].clone()
    }

    /// The gate says what the request then answers: `reason` with `refused`, or
    /// that it is open. Only an open one lets the job go.
    async fn assert_gate(
        &self,
        token: Option<&str>,
        gate: Gate,
        job_id: i64,
        refused: Option<(&str, StatusCode)>,
    ) {
        assert_eq!(
            self.gate_of(token, job_id).await,
            serde_json::json!({
                "action": gate.action(),
                "allowed": refused.is_none(),
                "reason": refused.map(|(reason, _)| reason),
            }),
            "job {job_id}"
        );
        let wanted = refused.map_or(StatusCode::OK, |(_, status)| status);
        let (status, body) = self.ask_as(token, gate, job_id).await;
        assert_eq!(status, wanted, "{refused:?}: {body}");
    }

    /// Who may approve besides the administrators, and how many have to.
    async fn approvers(&self, protected: bool, required: i32, approvers: Vec<i64>) {
        ci_environment_ops::update_with_approvers(
            &self.db,
            None,
            self.environment_id,
            self.repo_id,
            "production".to_string(),
            protected,
            required,
            chrono::Utc::now(),
            approvers,
        )
        .await
        .expect("change the environment");
    }

    /// The pipeline's status, then those of its stages and of its jobs.
    async fn statuses(&self) -> Vec<String> {
        let mut statuses = vec![
            pipeline_ops::get_pipeline(&self.db, self.pipeline_id)
                .await
                .expect("read the pipeline")
                .expect("the pipeline exists")
                .status,
        ];
        let stages = pipeline_ops::list_stages_by_pipeline(&self.db, self.pipeline_id)
            .await
            .expect("read the stages");
        statuses.extend(stages.into_iter().map(|stage| stage.status));
        for job_id in self.jobs.iter().flatten() {
            statuses.push(self.job(*job_id).await.status);
        }
        statuses
    }

    async fn job(&self, job_id: i64) -> rg_db::entities::pipeline_job::Model {
        pipeline_ops::get_job(&self.db, job_id)
            .await
            .expect("read the job")
            .expect("the job exists")
    }

    /// What a registered runner is offered next.
    async fn offered(&self) -> Option<i64> {
        pipeline_ops::find_pending_job_matching_labels(&self.db, self.repo_id, &[])
            .await
            .expect("ask for a job")
            .map(|job| job.id)
    }

    /// The runner is offered these jobs, one after another, and then no more.
    async fn runs(&self, job_ids: &[i64]) {
        for job_id in job_ids {
            assert_eq!(self.offered().await, Some(*job_id));
            self.run(*job_id).await;
        }
        assert_eq!(self.offered().await, None);
    }

    /// A registered runner takes the released job and ends it well.
    async fn run(&self, job_id: i64) {
        let (runner, _) = runner_ops::register_runner(
            &self.db,
            None,
            self.repo_id,
            &format!("runner-{job_id}"),
            "[]",
            None,
            None,
            None,
        )
        .await
        .expect("register a runner");
        assert!(pipeline_ops::assign_job(&self.db, job_id, runner.id)
            .await
            .expect("assign the job"));
        let assigned = self.job(job_id).await;
        let now = chrono::Utc::now().naive_utc();
        assert!(pipeline_ops::start_runner_job(&self.db, &assigned, now)
            .await
            .expect("start the job"));
        assert!(
            pipeline_ops::finish_runner_job(
                &self.db,
                runner.id,
                &assigned,
                "success",
                Some(0),
                None,
                Some(now),
            )
            .await
            .expect("finish the job")
            .job_settled
        );
    }
}

/// The later job is refused with nothing written, and is let through as soon as
/// the stage in front of it has finished.
async fn a_later_stage_waits_for_the_one_ahead(name: &str, gate: Gate) {
    let gated = gated(name, gate, &[1, 1]).await;
    let (first, second) = (gated.jobs[0][0], gated.jobs[1][0]);
    let waits = gate.status();
    let at_the_first = [waits, waits, "pending", waits, waits];
    assert_eq!(gated.statuses().await, at_the_first, "{gate:?}");

    let (status, body) = gated.ask(gate, second).await;
    assert_eq!(status, StatusCode::CONFLICT, "{gate:?}: {body}");
    assert_eq!(gated.statuses().await, at_the_first, "{gate:?}");
    assert_eq!(
        ci_environment_ops::live_approver_ids(&gated.db, second)
            .await
            .expect("read the votes"),
        Vec::<i64>::new(),
        "{gate:?}: a vote was kept for a stage nobody has reached"
    );

    let (status, body) = gated.ask(gate, first).await;
    assert_eq!(status, StatusCode::OK, "{gate:?}: {body}");
    // Still not its turn: the first stage has yet to run.
    let (status, body) = gated.ask(gate, second).await;
    assert_eq!(status, StatusCode::CONFLICT, "{gate:?}: {body}");
    gated.run(first).await;
    assert_eq!(
        gated.statuses().await,
        [waits, "success", waits, "success", waits],
        "{gate:?}"
    );

    let (status, body) = gated.ask(gate, second).await;
    assert_eq!(status, StatusCode::OK, "{gate:?}: {body}");
    gated.run(second).await;
    assert_eq!(gated.statuses().await, ["success"; 5], "{gate:?}");
}

#[tokio::test]
async fn play_of_a_later_stage_waits_for_the_one_ahead() {
    a_later_stage_waits_for_the_one_ahead("gate-order-play", Gate::Manual).await;
}

#[tokio::test]
async fn approval_of_a_later_stage_waits_for_the_one_ahead() {
    a_later_stage_waits_for_the_one_ahead("gate-order-approve", Gate::Approval).await;
}

/// Everybody presses Play on another job of the reached stage at once. One is
/// first; for the others the pipeline is no longer waiting, as it is for
/// anybody who comes a second later.
#[tokio::test]
async fn one_of_several_plays_at_once_goes_through() {
    const JOBS: usize = 6;
    let gated = std::sync::Arc::new(gated("gate-order-race", Gate::Manual, &[JOBS]).await);
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(JOBS));
    let mut plays = Vec::new();
    for job_id in gated.jobs[0].clone() {
        let (gated, start) = (gated.clone(), start.clone());
        plays.push(tokio::spawn(async move {
            start.wait().await;
            gated.ask(Gate::Manual, job_id).await
        }));
    }
    let mut answers = Vec::new();
    for play in plays {
        answers.push(play.await.expect("a play panicked"));
    }
    let of = |wanted: StatusCode| answers.iter().filter(|(got, _)| *got == wanted).count();
    assert_eq!(
        (of(StatusCode::OK), of(StatusCode::CONFLICT)),
        (1, JOBS - 1),
        "{answers:?}"
    );
    let statuses = gated.statuses().await;
    let waiting = statuses.iter().filter(|status| *status == "manual").count();
    assert_eq!(waiting, JOBS - 1, "{statuses:?}");
}

/// Two approvals of one stage are not in each other's way: the pipeline waits
/// at that stage until the last of its jobs is approved.
#[tokio::test]
async fn approvals_of_one_stage_do_not_wait_for_each_other() {
    let gated = gated("gate-order-both", Gate::Approval, &[2]).await;
    for (job_id, pipeline) in gated.jobs[0].iter().zip(["waiting_approval", "pending"]) {
        let (status, body) = gated.ask(Gate::Approval, *job_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(gated.job(*job_id).await.status, "pending");
        assert_eq!(gated.statuses().await[0], pipeline);
    }
}

/// The page offers what the server would do: the job says who reads it may let
/// it go, by the rule the request is judged by.
#[tokio::test]
async fn a_manual_job_says_who_may_play_it() {
    let gated = gated("gate-says-play", Gate::Manual, &[1, 1]).await;
    let (first, second) = (gated.jobs[0][0], gated.jobs[1][0]);
    let owner = Some(gated.token.as_str());
    let (reader, _) = register_full(&gated.base, "play-reader", "play-reader@example.test").await;

    let not_reached = Some(("not_reached", StatusCode::CONFLICT));
    gated
        .assert_gate(owner, Gate::Manual, second, not_reached)
        .await;
    let no_write = Some(("no_write_access", StatusCode::FORBIDDEN));
    gated
        .assert_gate(Some(&reader), Gate::Manual, first, no_write)
        .await;
    let sign_in = Some(("sign_in", StatusCode::UNAUTHORIZED));
    gated.assert_gate(None, Gate::Manual, first, sign_in).await;

    gated.assert_gate(owner, Gate::Manual, first, None).await;
    // Released, it waits for nobody any more.
    assert_eq!(gated.gate_of(owner, first).await, serde_json::Value::Null);
    // Nor does a job whose pipeline is over.
    assert!(
        pipeline_ops::cancel_pipeline_chain(&gated.db, gated.pipeline_id)
            .await
            .expect("cancel the pipeline")
    );
    assert_eq!(gated.gate_of(owner, second).await, serde_json::Value::Null);
}

#[tokio::test]
async fn a_job_awaiting_approval_says_who_may_approve_it() {
    let gated = gated("gate-says-approve", Gate::Approval, &[1, 1]).await;
    let (first, second) = (gated.jobs[0][0], gated.jobs[1][0]);
    let owner = Some(gated.token.as_str());
    let (approver, approver_id) =
        register_full(&gated.base, "the-approver", "the-approver@example.test").await;
    let (reader, _) = register_full(&gated.base, "gate-reader", "gate-reader@example.test").await;
    gated.approvers(true, 2, vec![approver_id]).await;

    let not_reached = Some(("not_reached", StatusCode::CONFLICT));
    gated
        .assert_gate(owner, Gate::Approval, second, not_reached)
        .await;
    let not_approver = Some(("not_an_approver", StatusCode::FORBIDDEN));
    gated
        .assert_gate(Some(&reader), Gate::Approval, first, not_approver)
        .await;
    let sign_in = Some(("sign_in", StatusCode::UNAUTHORIZED));
    gated
        .assert_gate(None, Gate::Approval, first, sign_in)
        .await;
    // The answer is about the one who reads. Who else might be asked is for the
    // administrators, on the environment.
    for reader in [Some(reader.as_str()), None] {
        let body = gated.read_as(reader, "").await;
        assert!(!body.contains("the-approver"), "{body}");
        assert!(!body.contains("approver_ids"), "{body}");
    }

    // One of two: enough for nobody to go on, and theirs is given.
    gated.assert_gate(owner, Gate::Approval, first, None).await;
    assert_eq!(gated.job(first).await.status, "waiting_approval");
    let already = Some(("already_approved", StatusCode::CONFLICT));
    gated
        .assert_gate(owner, Gate::Approval, first, already)
        .await;
    gated
        .assert_gate(Some(&approver), Gate::Approval, first, None)
        .await;
    assert_eq!(gated.job(first).await.status, "pending");
}

/// A bot of an administrator reads the pipeline as well as they do, and does
/// not approve a deployment for them.
#[tokio::test]
async fn a_job_awaiting_approval_tells_a_bot_to_leave_it_to_a_person() {
    let gated = gated("gate-says-bot", Gate::Approval, &[1]).await;
    let client = reqwest::Client::new();
    let post = |path: &str, body: serde_json::Value| {
        let request = client
            .post(format!("{}/api/v1{path}", gated.base))
            .bearer_auth(&gated.token)
            .json(&body);
        async move {
            let response = request.send().await.expect("set the bot up");
            assert!(response.status().is_success(), "{}", response.status());
            response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_default()
        }
    };
    post("/users/bots", serde_json::json!({ "username": "gate-bot" })).await;
    post(
        "/repos/gate-says-bot/gate-says-bot/collaborators",
        serde_json::json!({ "username": "gate-bot", "permission": "admin" }),
    )
    .await;
    let token = post(
        "/users/bots/gate-bot/tokens",
        serde_json::json!({ "name": "deploy" }),
    )
    .await["token"]
        .as_str()
        .expect("the bot has a token")
        .to_string();
    gated
        .assert_gate(
            Some(&token),
            Gate::Approval,
            gated.jobs[0][0],
            Some(("needs_person", StatusCode::FORBIDDEN)),
        )
        .await;
}

/// What stands in the way of everybody is said as well: the environment is not
/// there to approve for, or nobody has approved the code's CI.
#[tokio::test]
async fn a_gate_says_what_nobody_can_get_past() {
    let gated = gated("gate-says-no", Gate::Approval, &[1]).await;
    let owner = Some(gated.token.as_str());
    gated.approvers(false, 1, Vec::new()).await;
    let no_environment = Some(("no_environment", StatusCode::CONFLICT));
    gated
        .assert_gate(owner, Gate::Approval, gated.jobs[0][0], no_environment)
        .await;

    for (name, gate) in [
        ("gate-held-approve", Gate::Approval),
        ("gate-held-play", Gate::Manual),
    ] {
        let gated = self::gated(name, gate, &[1]).await;
        // The head of a pull request that is not there: whose code it is cannot
        // be told, so it is nobody's here.
        gated
            .db
            .execute_unprepared(&format!(
                "UPDATE pipelines SET ref_name = 'refs/pull/999/head' WHERE id = {}",
                gated.pipeline_id
            ))
            .await
            .expect("make the code somebody else's");
        let held = Some(("held_code", StatusCode::CONFLICT));
        gated
            .assert_gate(Some(&gated.token), gate, gated.jobs[0][0], held)
            .await;
    }
}

/// W14I-R1: nobody is offered the first stage of such a pipeline while it waits
/// for a person at the second, so the second is let go although the first has
/// not run. It does not run ahead of the first for that.
#[tokio::test]
async fn a_pipeline_parked_by_v0_4_6_goes_on_from_its_first_stage() {
    for (name, gate) in [
        ("parked-play", Gate::Manual),
        ("parked-approve", Gate::Approval),
    ] {
        let gated = left_by_v0_4_6(name, &[None, Some(gate)]).await;
        let (build, ship) = (gated.jobs[0][0], gated.jobs[1][0]);
        assert_eq!(
            gated.statuses().await,
            [
                gate.status(),
                "pending",
                gate.status(),
                "pending",
                gate.status()
            ]
        );
        assert_eq!(gated.offered().await, None, "{gate:?}");

        gated
            .assert_gate(Some(&gated.token), gate, ship, None)
            .await;
        gated.runs(&[build, ship]).await;
        assert_eq!(gated.statuses().await, ["success"; 5], "{gate:?}");
    }
}

/// Of several gates it parked at, the first one is asked about first. The
/// pipeline may have the status of another: a stage that waits for Play stands
/// ahead of one that waits for an approval.
#[tokio::test]
async fn a_pipeline_parked_by_v0_4_6_at_several_gates_opens_them_in_order() {
    let not_reached = Some(("not_reached", StatusCode::CONFLICT));

    let gated = left_by_v0_4_6(
        "parked-twice",
        &[None, Some(Gate::Manual), Some(Gate::Manual)],
    )
    .await;
    let [build, stage, ship] = [0, 1, 2].map(|order| gated.jobs[order][0]);
    let owner = Some(gated.token.as_str());
    gated
        .assert_gate(owner, Gate::Manual, ship, not_reached)
        .await;
    gated.assert_gate(owner, Gate::Manual, stage, None).await;
    gated.runs(&[build, stage]).await;
    assert_eq!(gated.statuses().await[0], "manual");
    gated.assert_gate(owner, Gate::Manual, ship, None).await;
    gated.runs(&[ship]).await;
    assert_eq!(gated.statuses().await, ["success"; 7]);

    let gated = left_by_v0_4_6(
        "parked-mixed",
        &[Some(Gate::Manual), None, Some(Gate::Approval)],
    )
    .await;
    let [start, build, ship] = [0, 1, 2].map(|order| gated.jobs[order][0]);
    let owner = Some(gated.token.as_str());
    assert_eq!(gated.statuses().await[0], "waiting_approval");
    gated
        .assert_gate(owner, Gate::Approval, ship, not_reached)
        .await;
    gated.assert_gate(owner, Gate::Manual, start, None).await;
    gated.runs(&[start, build]).await;
    assert_eq!(gated.statuses().await[0], "waiting_approval");
    gated.assert_gate(owner, Gate::Approval, ship, None).await;
    gated.runs(&[ship]).await;
    assert_eq!(gated.statuses().await, ["success"; 7]);
}

/// One whose later stage was let go before this was refused: it left the first
/// stage unasked, and no runner has anything to take.
#[tokio::test]
async fn a_pipeline_sent_on_past_a_gate_still_opens_it() {
    let gated = gated("sent-past", Gate::Manual, &[1, 1]).await;
    let (first, second) = (gated.jobs[0][0], gated.jobs[1][0]);
    assert!(pipeline_ops::play_manual_job(&gated.db, second)
        .await
        .expect("let the later job go"));
    pipeline_ops::update_pipeline_status(&gated.db, gated.pipeline_id, "pending", None, None)
        .await
        .expect("send the pipeline on");
    assert_eq!(gated.offered().await, None);

    gated
        .assert_gate(Some(&gated.token), Gate::Manual, first, None)
        .await;
    gated.runs(&[first, second]).await;
    assert_eq!(gated.statuses().await, ["success"; 5]);
}
