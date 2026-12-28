//! A job's log from an external runner while the job runs (ADR-0001 D10,
//! card_e925c7cedd46, card_dffba24313ed).
//!
//! Driven over HTTP the way `rg-runner` sends it: numbered pieces with
//! `x-job-log-seq`, then the whole log with `x-job-log-mode: replace`. What is
//! proven here is the server's half — the masking across pieces, the numbers,
//! the order against the final log, and that a subscriber hears it live.

use crate::common::ws::handshake_request;
use crate::common::{register_full, spawn_test_app_with_db};
use futures::StreamExt;
use sea_orm::DatabaseConnection;
use tokio_tungstenite::tungstenite::Message;

const SECRET: &str = "live-secret-0123456789";

async fn create_repo(base: &str, token: &str, name: &str) -> i64 {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name, "is_private": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

/// A running job held by a fresh runner, issued [`SECRET`] — what the
/// server masks the log with.
async fn seed(base: &str, db: &DatabaseConnection, who: &str) -> (String, i64, i64, String) {
    let (owner_token, owner_id) = register_full(base, who, &format!("{who}@example.com")).await;
    let repo_id = create_repo(base, &owner_token, &format!("{who}-repo")).await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        db,
        None,
        repo_id,
        &format!("{who}-runner"),
        "",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "1234567890123456789012345678901234567890",
        "refs/heads/main",
        "push",
        Some(owner_id),
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        db, stage.id, "agent", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .unwrap();
    let key = rg_core::auth::encryption::derive_key(crate::common::TEST_ENCRYPTION_KEY);
    let mask =
        rg_core::auth::encryption::encrypt(&serde_json::json!([SECRET]).to_string(), &key).unwrap();
    rg_db::ops::runner_ops::mark_polling_runner_online(db, runner.id)
        .await
        .unwrap();
    rg_db::ops::pipeline_ops::assign_job_with_mask_snapshot(db, job.id, runner.id, &mask, None)
        .await
        .unwrap();
    (owner_token, runner.id, job.id, runner_token)
}

async fn piece(
    base: &str,
    runner_id: i64,
    job_id: i64,
    token: &str,
    seq: u64,
    text: &str,
) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(token)
        .header("x-job-log-seq", seq.to_string())
        .body(text.to_string())
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

async fn stored(db: &DatabaseConnection, job_id: i64) -> String {
    let total = rg_db::ops::pipeline_ops::get_job_log_slice(db, job_id, 0, 0)
        .await
        .unwrap()
        .unwrap()
        .total_length
        .unwrap();
    rg_db::ops::pipeline_ops::get_job_log_slice(db, job_id, 0, total)
        .await
        .unwrap()
        .unwrap()
        .content
        .unwrap()
}

#[tokio::test]
async fn a_live_log_is_masked_across_pieces_written_once_and_heard_before_the_job_ends() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, runner_id, job_id, runner_token) = seed(&base, &db, "live_log").await;

    let (mut socket, _) = tokio_tungstenite::connect_async(handshake_request(
        &base,
        &format!("/api/v1/ws/job/{job_id}"),
        Some(&owner_token),
    ))
    .await
    .expect("the owner may follow the job's log");
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(&welcome, Message::Text(text) if text.contains("\"connected\"")));

    // The secret is cut by the border of two pieces.
    let (cut, rest) = SECRET.split_at(9);
    let first = format!("step one done\nusing {cut}");
    // The end of what arrived is held back until it can no longer be the
    // start of a secret; a long enough line after it lets it out.
    let padding = "-".repeat(80);
    let second = format!("{rest} for the agent\nstep two running\n{padding}\n");
    assert_eq!(
        piece(&base, runner_id, job_id, &runner_token, 0, &first)
            .await
            .0,
        200
    );
    // A retry of a piece already taken: acknowledged, written once.
    let (status, body) = piece(&base, runner_id, job_id, &runner_token, 0, &first).await;
    assert_eq!((status, body["status"].as_str()), (200, Some("duplicate")));
    assert_eq!(
        piece(&base, runner_id, job_id, &runner_token, 1, &second)
            .await
            .0,
        200
    );

    let live = stored(&db, job_id).await;
    assert!(live.starts_with("step one done\nusing "), "{live}");
    assert!(live.contains("***"), "{live}");
    for half in [cut, rest] {
        assert!(
            !live.contains(half),
            "half of the secret reached the database: {live}"
        );
    }
    assert_eq!(
        live.matches("step one done").count(),
        1,
        "the retried piece doubled: {live}"
    );

    // The job is still running, and its subscriber already heard the text.
    let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rg_db::ops::pipeline_ops::is_active_pipeline_work(&job.status),
        "{}",
        job.status
    );
    assert!(live.contains("step two running"), "{live}");
    let mut heard = String::new();
    while !heard.contains("step two running") {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("the live text reaches the subscriber while the job runs")
            .unwrap()
            .unwrap();
        if let Message::Text(text) = frame {
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["event_type"], "job_log");
            assert_eq!(event["data"]["replaced"], false);
            heard.push_str(event["data"]["log"].as_str().unwrap());
        }
    }
    for half in [cut, rest] {
        assert!(
            !heard.contains(half),
            "half of the secret reached the WebSocket: {heard}"
        );
    }

    // The whole log replaces the live one, and closes it.
    let whole =
        format!("step one done\nusing {SECRET} for the agent\nstep two running\nall done\n");
    let response = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(&runner_token)
        .header("x-job-log-mode", "replace")
        .body(whole)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        stored(&db, job_id).await,
        "step one done\nusing *** for the agent\nstep two running\nall done\n"
    );
    let replaced = loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = frame {
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            if event["data"]["replaced"] == true {
                break event;
            }
        }
    };
    assert!(replaced["data"]["log"]
        .as_str()
        .unwrap()
        .ends_with("all done\n"));

    // A live piece after the final log is refused and changes nothing.
    let (status, _) = piece(&base, runner_id, job_id, &runner_token, 2, "late\n").await;
    assert_eq!(status, 409);
    assert!(!stored(&db, job_id).await.contains("late"));
}

async fn upload_whole(base: &str, runner_id: i64, job_id: i64, token: &str, log: &str) -> u16 {
    reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(token)
        .header("x-job-log-mode", "replace")
        .body(log.to_string())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// W18L-R3: a server that does not know how the piece before ended — another one,
/// or the same after a restart — cannot tell the second half of a secret from other
/// text. It writes none of it: the live log ends with a line that says so, on
/// every server, and the whole log comes at the end.
#[tokio::test]
async fn a_live_log_ends_where_its_masking_was_lost() {
    let (first, db) = spawn_test_app_with_db().await;
    let second = crate::common::spawn_test_app_over_db(db.clone()).await;
    let third = crate::common::spawn_test_app_over_db(db.clone()).await;
    let (_, runner_id, job_id, token) = seed(&first, &db, "live_log_lost").await;
    let send = |base: String, number: u64, text: String| {
        let token = token.clone();
        async move { piece(&base, runner_id, job_id, &token, number, &text).await }
    };

    let (cut, rest) = SECRET.split_at(9);
    let begun = format!("using {cut}");
    assert_eq!(send(first.clone(), 0, begun.clone()).await.0, 200);
    // Its answer was lost, and it is sent again to the second server, which has
    // read it now. The third has not.
    let (status, body) = send(second.clone(), 0, begun).await;
    assert_eq!((status, body["status"].as_str()), (200, Some("duplicate")));

    assert_eq!(
        send(third.clone(), 1, format!("{rest} and more\n")).await.0,
        409
    );
    let ended = stored(&db, job_id).await;
    assert!(
        ended.starts_with("using \n[plombir-git] the live log cannot go on"),
        "{ended}"
    );
    assert!(!ended.contains(cut) && !ended.contains(rest), "{ended}");
    // Neither server takes more of it, and the line is there once.
    for base in [&first, &second, &third] {
        assert_eq!(send(base.clone(), 1, format!("{rest}\n")).await.0, 409);
        assert_eq!(stored(&db, job_id).await, ended);
    }

    let whole = format!("using {SECRET} and more\nall done\n");
    assert_eq!(
        upload_whole(&second, runner_id, job_id, &token, &whole).await,
        200
    );
    let whole = "using *** and more\nall done\n";
    assert_eq!(stored(&db, job_id).await, whole);
    for base in [&first, &second, &third] {
        assert_eq!(send(base.clone(), 1, "late\n".into()).await.0, 409);
    }
    assert_eq!(stored(&db, job_id).await, whole);
}

/// The whole log came to one server, and a piece that was on its way reaches the
/// other one, which has followed the live log from its start.
#[tokio::test]
async fn a_late_piece_on_another_server_does_not_follow_the_whole_log() {
    let (first, db) = spawn_test_app_with_db().await;
    let second = crate::common::spawn_test_app_over_db(db.clone()).await;
    let (_, runner_id, job_id, token) = seed(&first, &db, "live_log_late").await;
    assert_eq!(
        piece(&first, runner_id, job_id, &token, 0, "one\n").await.0,
        200
    );
    assert_eq!(
        upload_whole(&second, runner_id, job_id, &token, "one\ntwo\n").await,
        200
    );
    assert_eq!(
        piece(&first, runner_id, job_id, &token, 1, "two\n").await.0,
        409
    );
    assert_eq!(stored(&db, job_id).await, "one\ntwo\n");
}

/// W18L-R1: a runner that sends without end fills the database only so far.
#[tokio::test]
async fn a_live_log_has_a_limit_on_the_server_too() {
    const LIMIT: usize = 8 * 1024 * 1024;

    let (base, db) = spawn_test_app_with_db().await;
    let (_, runner_id, job_id, token) = seed(&base, &db, "live_log_full").await;
    let part = "0123456\n".repeat(LIMIT / 3 / 8);
    let mut answers = Vec::new();
    for number in 0..6 {
        answers.push(
            piece(&base, runner_id, job_id, &token, number, &part)
                .await
                .0,
        );
    }
    assert_eq!(answers, [200, 200, 200, 409, 409, 409]);
    let live = stored(&db, job_id).await;
    assert!(live.len() < LIMIT + 1024, "{} bytes", live.len());
    let last = live.lines().last().unwrap();
    assert!(
        last.contains("the live log is at its limit of 8 MiB"),
        "{last}"
    );
    assert_eq!(live.matches("at its limit").count(), 1);
    assert_eq!(
        upload_whole(&base, runner_id, job_id, &token, "the end of it\n").await,
        200
    );
    assert_eq!(stored(&db, job_id).await, "the end of it\n");
}

#[tokio::test]
async fn a_piece_number_that_is_not_a_number_is_refused() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_, runner_id, job_id, runner_token) = seed(&base, &db, "live_log_bad").await;
    let response = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
        ))
        .bearer_auth(&runner_token)
        .header("x-job-log-seq", "first")
        .body("text")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(stored(&db, job_id).await, "");
}

/// W18L-R6: a runner whose live log ends early says so in a piece that does not
/// follow what it had sent. The half of a secret that came before it is dropped.
/// One that says `false` is a piece like any other.
#[tokio::test]
async fn half_a_secret_before_the_end_of_a_live_log_is_not_shown() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_, runner_id, job_id, token) = seed(&base, &db, "live_log_cut").await;
    let half = &SECRET[..SECRET.len() / 2];
    let rest = format!("{}\n", &SECRET[half.len()..]);
    let send = |seq: &'static str, cut: &'static str, text: String| {
        let sent = reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/log"
            ))
            .bearer_auth(&token)
            .header("x-job-log-seq", seq)
            .header("x-job-log-cut", cut)
            .body(text)
            .send();
        async { sent.await.unwrap().status().as_u16() }
    };
    assert_eq!(send("0", "false", format!("key={half}")).await, 200);
    assert_eq!(send("1", "false", rest).await, 200);
    assert_eq!(send("2", "false", format!("key={half}")).await, 200);
    // Sent again after a lost answer, it is there once.
    for _ in 0..2 {
        let why = "\n[plombir-git-runner] it ends here\n".to_string();
        assert_eq!(send("3", "true", why).await, 200);
    }
    assert_eq!(
        stored(&db, job_id).await,
        "key=***\nkey=\n[plombir-git-runner] it ends here\n"
    );
}

/// W18L-N7: what masks a live log takes memory, a lot of it when a repository has
/// many secrets. It is let go of when the job ends, whatever ends it.
#[tokio::test]
async fn the_live_log_of_a_job_that_ended_is_not_kept() {
    let (base, db, state) = crate::common::spawn_test_app_with_state().await;
    for end in ["finish", "cancel", "canceled elsewhere"] {
        let user = format!("live_log_{}", end.replace(' ', "_"));
        let (owner_token, runner_id, job_id, token) = seed(&base, &db, &user).await;
        let (status, _) = piece(&base, runner_id, job_id, &token, 0, "running\n").await;
        assert_eq!(status, 200);
        let sweep = || async {
            rg_http::sweep_stuck_jobs(&state, &rg_http::hearing::Hearing::default()).await;
            state.live_job_logs.followed()
        };
        assert_eq!(sweep().await, [job_id], "{end}: the job still runs");

        let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        let pipeline = rg_db::ops::pipeline_ops::get_stage_by_id(&db, job.stage_id)
            .await
            .unwrap()
            .unwrap()
            .pipeline_id;
        let client = reqwest::Client::new();
        let request = match end {
            "finish" => client
                .post(format!(
                    "{base}/api/v1/runners/{runner_id}/jobs/{job_id}/finish"
                ))
                .bearer_auth(&token)
                .json(&serde_json::json!({"status": "success", "exit_code": 0})),
            "cancel" => client
                .post(format!(
                    "{base}/api/v1/repos/{user}/{user}-repo/pipelines/{pipeline}/cancel"
                ))
                .bearer_auth(&owner_token),
            _ => {
                assert!(
                    rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline)
                        .await
                        .unwrap()
                );
                assert_eq!(sweep().await, [0_i64; 0], "{end}");
                continue;
            }
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200, "{end}");
        assert_eq!(state.live_job_logs.followed(), [0_i64; 0], "{end}");
    }
}
